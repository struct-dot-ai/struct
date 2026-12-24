/** `struct agent artifacts list|show|versions|pdf` against the local Struct fixture (built CLI). */
import assert from 'node:assert/strict';
import {
  chmod,
  mkdir,
  readdir,
  readFile,
  readlink,
  stat,
  symlink,
  writeFile,
} from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { parseSince } from '../dist/commands/artifacts.js';
import {
  loginApproving,
  removeHome,
  runCli,
  startCli,
  startStruct,
  tempHome,
} from './helpers/fixture.mjs';

let struct;
let home;

const ID = 'a'.repeat(32);
const OTHER = 'b'.repeat(32);

function report(id, workspace, titles, extra = {}) {
  return {
    id,
    workspace,
    kind: 'investigation',
    visibility: 'team',
    ownerUserId: null,
    ownerAgentId: 'agent-1',
    createdAt: '2026-10-01T09:00:00Z',
    updatedAt: '2026-10-02T10:30:00Z',
    versions: titles.map((title, index) => ({
      title,
      markdown: `# ${title}\n\nFinding ${index + 1}.${extra.diagram ? '\n\n```mermaid\ngraph TD\n  A --> B\n```' : ''}`,
      authorUserId: null,
      authorAgentId: 'agent-1',
      createdAt: `2026-10-0${index + 1}T10:30:00Z`,
    })),
    ...Object.fromEntries(Object.entries(extra).filter(([key]) => key !== 'diagram')),
  };
}

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  struct.state.envTokens = { at_acme: 't-acme' };
  struct.state.artifacts = [
    report(ID, 't-acme', ['Checkout failures', 'Checkout failures, corrected'], { diagram: true }),
    report(OTHER, 't-acme', ['Mine'], {
      visibility: 'private',
      ownerUserId: 'user_1',
      ownerAgentId: null,
    }),
    report('c'.repeat(32), 't-demo', ['Another workspace']),
  ];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const opts = (extra = {}) => ({
  home,
  server: struct.origin(),
  env: { STRUCT_TOKEN: 'at_acme' },
  ...extra,
});

async function json(args, extra) {
  const output = await runCli([...args, '--json'], opts(extra));
  assert.equal(output.lines.length, output.code === 0 || output.stdout ? 1 : 0, output.stdout);
  return { ...output, data: output.stdout ? JSON.parse(output.stdout) : null };
}

const lastRequest = (pathname) => struct.state.requests.filter((r) => r.path === pathname).at(-1);

test('list prints the typed page as one JSON document and passes the filters', async () => {
  const { code, data } = await json([
    'agent',
    'artifacts',
    'list',
    '--search',
    'checkout',
    '--kind',
    'plan',
    '--since',
    '2026-10-01',
    '--limit',
    '1',
  ]);
  assert.equal(code, 0);
  assert.deepEqual(lastRequest('/api/artifacts').query, {
    search: 'checkout',
    kind: 'plan',
    since: '2026-10-01T00:00:00.000Z',
    limit: '1',
  });
  assert.equal(lastRequest('/api/artifacts').authorization, 'Bearer at_acme');
  assert.equal(data.artifacts.length, 1);
  assert.equal(data.artifacts[0].id, ID);
  assert.equal(data.artifacts[0].title, 'Checkout failures, corrected');
  assert.equal(data.artifacts[0].latestVersion, 2);
  assert.equal(data.nextCursor, '1');

  const next = await json(['agent', 'artifacts', 'list', '--cursor', data.nextCursor]);
  assert.deepEqual(
    next.data.artifacts.map((item) => item.id),
    [OTHER]
  );
  assert.equal(next.data.nextCursor, null);
});

test('list in text mode prints one row per report and the next-page hint on stderr', async () => {
  const { code, stdout, stderr } = await runCli(['agent', 'artifacts', 'list', '--limit', '1'], opts());
  assert.equal(code, 0);
  assert.equal(
    stdout,
    `${ID}  2026-10-02 10:30  investigation  team  v2  Checkout failures, corrected\n`
  );
  assert.match(stderr, /More: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent artifacts list --limit 1 --cursor 1\n/);
});

test('the next-page hint keeps the filters, with a relative --since as its cutoff', async () => {
  const before = Date.now();
  const { code, stderr } = await runCli(
    [
      'agent',
      'artifacts',
      'list',
      '--search',
      "it's down",
      '--kind',
      'investigation',
      '--since',
      '7d',
      '--limit',
      '1',
    ],
    opts()
  );
  assert.equal(code, 0);
  const since = lastRequest('/api/artifacts').query.since;
  assert.ok(Math.abs(Date.parse(since) - (before - 7 * 86_400_000)) < 60_000, since);
  assert.ok(
    stderr.includes(
      `More: struct --mode cloud --server ${struct.origin()} agent artifacts list --search 'it'\\''s down' --kind investigation --since ${since} --limit 1 --cursor 1\n`
    ),
    stderr
  );

  const next = await json([
    'agent',
    'artifacts',
    'list',
    '--search',
    "it's down",
    '--kind',
    'investigation',
    '--since',
    since,
    '--limit',
    '1',
    '--cursor',
    '1',
  ]);
  assert.equal(next.code, 0);
  assert.deepEqual(lastRequest('/api/artifacts').query, {
    search: "it's down",
    kind: 'investigation',
    since,
    cursor: '1',
    limit: '1',
  });
});

test('a login only lists its own workspace', async () => {
  struct.state.approve = 't-demo';
  const login = await loginApproving(['--no-browser'], { home, server: struct.origin() });
  assert.equal(login.code, 0, login.stderr);
  const { code, data } = await json(['agent', 'artifacts', 'list'], { env: {} });
  assert.equal(code, 0);
  assert.deepEqual(
    data.artifacts.map((item) => item.title),
    ['Another workspace']
  );
});

test('show prints the Markdown on stdout, or the full report with --json', async () => {
  const text = await runCli(['agent', 'artifacts', 'show', ID], opts());
  assert.equal(text.code, 0);
  assert.equal(
    text.stdout,
    '# Checkout failures, corrected\n\nFinding 2.\n\n```mermaid\ngraph TD\n  A --> B\n```\n'
  );
  assert.match(text.stderr, /investigation, team, version 2, saved 2026-10-02 10:30 UTC/);

  const pinned = await json(['agent', 'artifacts', 'show', ID, '--version', '1']);
  assert.equal(pinned.code, 0);
  assert.equal(lastRequest(`/api/artifacts/${ID}`).query.version, '1');
  assert.equal(pinned.data.version.version, 1);
  assert.equal(pinned.data.version.title, 'Checkout failures');
  assert.equal(pinned.data.id, ID);
});

test('versions lists history newest first and pages with --before', async () => {
  const { code, data } = await json(['agent', 'artifacts', 'versions', ID, '--limit', '1']);
  assert.equal(code, 0);
  assert.deepEqual(
    data.versions.map((item) => item.version),
    [2]
  );
  assert.equal(data.hasMore, true);
  const hinted = await runCli(['agent', 'artifacts', 'versions', ID, '--limit', '1'], opts());
  assert.match(
    hinted.stderr,
    new RegExp(`More: struct --mode cloud --server ${struct.origin()} agent artifacts versions ${ID} --before 2 --limit 1\n`)
  );
  const older = await runCli(['agent', 'artifacts', 'versions', ID, '--before', '2'], opts());
  assert.equal(older.code, 0);
  assert.equal(older.stdout, 'v1  2026-10-01 10:30  agent agent-1  Checkout failures\n');
});

test('a title with line breaks stays on one text row; JSON and Markdown keep it', async () => {
  struct.state.artifacts = [report(ID, 't-acme', ['Plan\ncontinued', 'Plan\r\n\r\n  revised'])];

  const list = await runCli(['agent', 'artifacts', 'list'], opts());
  assert.equal(list.code, 0);
  assert.equal(list.stdout, `${ID}  2026-10-02 10:30  investigation  team  v2  Plan revised\n`);

  const versions = await runCli(['agent', 'artifacts', 'versions', ID], opts());
  assert.equal(versions.code, 0);
  assert.equal(
    versions.stdout,
    'v2  2026-10-02 10:30  agent agent-1  Plan revised\nv1  2026-10-01 10:30  agent agent-1  Plan continued\n'
  );

  const show = await runCli(['agent', 'artifacts', 'show', ID], opts());
  assert.equal(show.code, 0);
  assert.equal(show.stdout, '# Plan\r\n\r\n  revised\n\nFinding 2.\n');
  assert.match(show.stderr, /\n\nPlan revised\ninvestigation, team, version 2/);

  const listed = await json(['agent', 'artifacts', 'list']);
  assert.equal(listed.data.artifacts[0].title, 'Plan\r\n\r\n  revised');
  const history = await json(['agent', 'artifacts', 'versions', ID]);
  assert.deepEqual(
    history.data.versions.map((item) => item.title),
    ['Plan\r\n\r\n  revised', 'Plan\ncontinued']
  );
});

test('pdf saves the export once and never overwrites without --force', async () => {
  const output = path.join(home, 'report.pdf');
  const first = await json(['agent', 'artifacts', 'pdf', ID, '-o', output]);
  assert.equal(first.code, 0);
  assert.deepEqual(first.data, { artifactId: ID, version: null, path: output, bytes: 37 });
  assert.equal(await readFile(output, 'utf8'), '%PDF-1.7 Checkout failures, corrected');
  assert.equal((await stat(output)).mode & 0o777, 0o600);
  // The report has a drawable diagram: the server leaves it out only when asked to.
  assert.deepEqual(struct.state.pdfBodies, [{ omitDiagrams: true }]);

  await writeFile(output, 'keep me');
  const again = await json(['agent', 'artifacts', 'pdf', ID, '-o', output, '--version', '1']);
  assert.equal(again.code, 1);
  assert.equal(again.data.error.code, 'file_exists');
  assert.equal(await readFile(output, 'utf8'), 'keep me');
  // Refused before asking Struct for the export.
  assert.equal(struct.state.pdfBodies.length, 1);

  await chmod(output, 0o644);
  const forced = await json(['agent', 'artifacts', 'pdf', ID, '-o', output, '--version', '1', '--force']);
  assert.equal(forced.code, 0);
  assert.equal(await readFile(output, 'utf8'), '%PDF-1.7 Checkout failures');
  // A replaced file is private too, and no temporary file is left behind.
  assert.equal((await stat(output)).mode & 0o777, 0o600);
  assert.deepEqual(
    (await readdir(home)).filter((name) => name.includes('report.pdf')),
    ['report.pdf']
  );

  const byDefault = await json(['agent', 'artifacts', 'pdf', ID, '--version', '2']);
  assert.equal(byDefault.code, 0);
  assert.equal(byDefault.data.path, path.join(home, `${ID}-v2.pdf`));
});

test('--force replaces a link at the destination without writing through it', async () => {
  const target = path.join(home, 'elsewhere.txt');
  await writeFile(target, 'not yours to change');
  await chmod(target, 0o644);
  const link = path.join(home, 'linked.pdf');
  await symlink(target, link);

  const refused = await json(['agent', 'artifacts', 'pdf', ID, '-o', link]);
  assert.equal(refused.data.error.code, 'file_exists');
  assert.equal(await readlink(link), target);

  const forced = await json(['agent', 'artifacts', 'pdf', ID, '-o', link, '--force']);
  assert.equal(forced.code, 0);
  assert.equal(await readFile(link, 'utf8'), '%PDF-1.7 Checkout failures, corrected');
  assert.equal(await readFile(target, 'utf8'), 'not yours to change');
  assert.equal((await stat(target)).mode & 0o777, 0o644);
});

test('pdf refuses a destination it cannot write before asking for the export', async () => {
  const missing = await json([
    'agent',
    'artifacts',
    'pdf',
    ID,
    '-o',
    path.join(home, 'missing', 'dir', 'x.pdf'),
  ]);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'output_dir_missing');
  assert.match(missing.data.error.message, /missing.dir is not an existing directory/);

  await writeFile(path.join(home, 'plain'), 'a file');
  const underFile = await json(['agent', 'artifacts', 'pdf', ID, '-o', path.join(home, 'plain', 'x.pdf')]);
  assert.equal(underFile.data.error.code, 'output_dir_missing');

  const folder = path.join(home, 'folder');
  await mkdir(folder);
  for (const extra of [[], ['--force']]) {
    const isDir = await json(['agent', 'artifacts', 'pdf', ID, '-o', folder, ...extra]);
    assert.equal(isDir.code, 1);
    assert.equal(isDir.data.error.code, 'output_is_directory');
    assert.match(isDir.data.error.message, /is a directory/);
  }
  assert.deepEqual(await readdir(folder), []);
  assert.deepEqual(struct.state.pdfBodies, []);
});

test('a destination the system will not let the CLI check or write is file_write_failed', async () => {
  // A link loop makes checking the directory fail (ELOOP), as a directory without search
  // permission does (EACCES); root ignores permissions, so the test uses the loop.
  const loop = path.join(home, 'loop');
  await symlink(loop, loop);
  const calls = withAttachment();
  for (const args of [
    ['agent', 'artifacts', 'pdf', ID, '-o', path.join(loop, 'x.pdf')],
    ['agent', 'artifacts', 'attachment', ID, '2', 'trace-1', '-o', path.join(loop, 'trace.json')],
  ]) {
    const refused = await json(args);
    assert.equal(refused.code, 1, refused.stderr);
    assert.equal(refused.data.error.code, 'file_write_failed');
    assert.match(refused.data.error.message, /^Could not save the file to .*loop.*: ELOOP/);
  }
  // Refused before the export or the download link was asked for.
  assert.deepEqual(struct.state.pdfBodies, []);
  assert.ok(!calls.some((call) => call.includes('/download')), calls.join(', '));

  // Writing the PDF fails (a directory where files cannot be created): the same code, not a
  // generic error.
  if ((await stat('/proc').catch(() => null))?.isDirectory()) {
    const unwritable = await json(['agent', 'artifacts', 'pdf', ID, '-o', '/proc/struct-test.pdf']);
    assert.equal(unwritable.code, 1, unwritable.stderr);
    assert.equal(unwritable.data.error.code, 'file_write_failed');
    assert.match(
      unwritable.data.error.message,
      /^Could not save the file to \/proc\/struct-test\.pdf: /
    );
  }
});

test('pdf errors keep their code and detail although the body is binary', async () => {
  struct.state.artifactStatus = 403;
  struct.state.artifactBody = {
    code: 'account_not_activated',
    message: 'Not activated',
    bookingUrl: 'https://cal.example/struct-setup',
  };
  const gated = await json(['agent', 'artifacts', 'pdf', ID, '-o', path.join(home, 'gated.pdf')]);
  assert.equal(gated.code, 1);
  assert.equal(gated.data.error.code, 'account_not_activated');
  assert.match(gated.data.error.message, /https:\/\/cal\.example\/struct-setup/);
  assert.equal(gated.data.error.bookingUrl, 'https://cal.example/struct-setup');

  // Without a booking page from the server, no bookingUrl field.
  struct.state.artifactBody = { code: 'account_not_activated', message: 'Not activated' };
  const noLink = await json(['agent', 'artifacts', 'list']);
  assert.equal(noLink.data.error.code, 'account_not_activated');
  assert.equal('bookingUrl' in noLink.data.error, false);

  struct.state.artifactStatus = 422;
  struct.state.artifactBody = { detail: 'The diagram images do not match this report' };
  const rejected = await json(['agent', 'artifacts', 'pdf', ID, '-o', path.join(home, 'rejected.pdf')]);
  assert.deepEqual(rejected.data.error, {
    code: 'invalid_request',
    message: 'The diagram images do not match this report',
  });

  struct.state.artifactStatus = 403;
  struct.state.artifactBody = null;
  const refused = await json(['agent', 'artifacts', 'pdf', ID, '-o', path.join(home, 'refused.pdf')]);
  assert.equal(refused.data.error.code, 'forbidden');
  assert.match(refused.data.error.message, /Fixture refusal/);
});

test('pdf requests get their own longer timeout; other requests keep the default', async () => {
  process.env.NO_PROXY = '127.0.0.1,localhost';
  const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
  const { artifactsPdfCommand, artifactsShowCommand } =
    await import('../dist/commands/artifacts.js');
  // Charts may take 45 s on the server, then a render queue and the render itself.
  assert.equal(TIMEOUTS.PDF_EXPORT_MS, 165_000);
  assert.equal(TIMEOUTS.DEFAULT_REQUEST_MS, 30_000);

  const saved = {
    url: API_CONFIG.BASE_URL,
    token: process.env.STRUCT_TOKEN,
    request: TIMEOUTS.DEFAULT_REQUEST_MS,
    pdf: TIMEOUTS.PDF_EXPORT_MS,
  };
  const log = console.log;
  API_CONFIG.BASE_URL = struct.origin();
  process.env.STRUCT_TOKEN = 'at_acme';
  TIMEOUTS.DEFAULT_REQUEST_MS = 100;
  TIMEOUTS.PDF_EXPORT_MS = 3000;
  struct.state.artifactDelayMs = 400;
  console.log = () => {};
  try {
    await assert.rejects(artifactsShowCommand(ID, {}), /timeout of 100ms exceeded/);
    const output = path.join(home, 'slow.pdf');
    await artifactsPdfCommand(ID, { output });
    assert.equal(await readFile(output, 'utf8'), '%PDF-1.7 Checkout failures, corrected');

    TIMEOUTS.PDF_EXPORT_MS = 100;
    await assert.rejects(
      artifactsPdfCommand(ID, { output: path.join(home, 'too-slow.pdf') }),
      /timeout of 100ms exceeded/
    );
  } finally {
    console.log = log;
    API_CONFIG.BASE_URL = saved.url;
    if (saved.token === undefined) delete process.env.STRUCT_TOKEN;
    else process.env.STRUCT_TOKEN = saved.token;
    TIMEOUTS.DEFAULT_REQUEST_MS = saved.request;
    TIMEOUTS.PDF_EXPORT_MS = saved.pdf;
  }
});

test('a missing artifact is reported without repeating the id, which can be a pasted secret', async () => {
  const pasted = 'sk-live-0123456789abcdefSECRET';
  for (const args of [
    ['agent', 'artifacts', 'show', pasted],
    ['agent', 'artifacts', 'show', pasted, '--version', '2'],
    ['agent', 'artifacts', 'versions', pasted],
  ]) {
    const asJson = await json(args);
    assert.equal(asJson.code, 1);
    assert.equal(asJson.data.error.code, 'not_found');
    const text = await runCli(args, opts());
    assert.equal(text.code, 1);
    for (const output of [asJson.stdout, asJson.stderr, text.stdout, text.stderr]) {
      assert.doesNotMatch(output, /sk-live|SECRET/, args.join(' '));
    }
  }
});

test('missing, refused and rejected requests have stable codes', async () => {
  const missing = await json(['agent', 'artifacts', 'show', 'c'.repeat(32)]);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'not_found');
  assert.match(missing.data.error.message, /not found, or you do not have access/);

  const missingVersion = await json(['agent', 'artifacts', 'show', ID, '--version', '9']);
  assert.equal(missingVersion.data.error.code, 'not_found');
  assert.match(missingVersion.data.error.message, /^Version 9 of that artifact was not found/);

  const forged = await json(['agent', 'artifacts', 'list', '--cursor', 'forged']);
  assert.equal(forged.code, 1);
  assert.deepEqual(forged.data.error, { code: 'invalid_request', message: 'Invalid cursor' });

  struct.state.artifactStatus = 403;
  const refused = await json(['agent', 'artifacts', 'versions', ID]);
  assert.equal(refused.code, 1);
  assert.equal(refused.data.error.code, 'forbidden');
  assert.match(refused.data.error.message, /Fixture refusal/);
});

test('not logged in or rejected logins exit 4', async () => {
  const anonymous = await json(['agent', 'artifacts', 'list'], { env: {} });
  assert.equal(anonymous.code, 4);
  assert.equal(anonymous.data.error.code, 'auth_required');

  const rejected = await json(['agent', 'artifacts', 'list'], { env: { STRUCT_TOKEN: 'at_unknown' } });
  assert.equal(rejected.code, 4);
  assert.equal(rejected.data.error.code, 'auth_required');
});

for (const args of [
  ['agent', 'artifacts', 'show', '../oauth/revoke'],
  ['agent', 'artifacts', 'show', 'a%2Fb'],
  ['agent', 'artifacts', 'versions', ID, '--before', '1'],
  ['agent', 'artifacts', 'show', ID, '--version', '0'],
  ['agent', 'artifacts', 'list', '--limit', '101'],
  ['agent', 'artifacts', 'list', '--limit', '2.5'],
  ['agent', 'artifacts', 'list', '--kind', 'memo'],
  ['agent', 'artifacts', 'list', '--search', '  '],
  ['agent', 'artifacts', 'list', '--since', '2026-10-01T09:00:00'],
  ['agent', 'artifacts', 'list', '--since', 'last week'],
  ['agent', 'artifacts', 'list', '--since', ''],
  ['agent', 'artifacts', 'list', '--cursor', ''],
  ['agent', 'artifacts', 'list', '--since', '2026-02-30'],
  ['agent', 'artifacts', 'list', '--since', '2026-13-01'],
  ['agent', 'artifacts', 'list', '--since', '2026-10-01T24:00:00Z'],
]) {
  test(`${args.slice(1).join(' ')} is a usage error that sends nothing`, async () => {
    const { code, data } = await json(args);
    assert.equal(code, 2);
    assert.equal(data.error.code, 'usage_error');
    assert.ok(!struct.state.requests.some((r) => r.path.startsWith('/api/artifacts')));
  });
}

test('--since accepts ages, dates and zoned times', () => {
  const now = Date.parse('2026-10-15T12:00:00Z');
  assert.equal(parseSince('7d', now), '2026-10-08T12:00:00.000Z');
  assert.equal(parseSince('12h', now), '2026-10-15T00:00:00.000Z');
  assert.equal(parseSince('30m', now), '2026-10-15T11:30:00.000Z');
  assert.equal(parseSince('2w', now), '2026-10-01T12:00:00.000Z');
  assert.equal(parseSince('2026-10-01'), '2026-10-01T00:00:00.000Z');
  assert.equal(parseSince('2026-10-01T09:00:00+02:00'), '2026-10-01T07:00:00.000Z');
  assert.equal(parseSince('2026-10-01T09:00:00Z'), '2026-10-01T09:00:00.000Z');
  assert.equal(parseSince('2028-02-29'), '2028-02-29T00:00:00.000Z');
  assert.equal(parseSince('2026-10-01T09:00+0200'), '2026-10-01T07:00:00.000Z');
});

test('--since refuses impossible calendar dates instead of rolling them over', () => {
  for (const value of [
    '2026-02-30',
    '2026-02-29',
    '2026-04-31',
    '2026-00-10',
    '2026-10-01T09:60:00Z',
  ]) {
    assert.throws(() => parseSince(value), { code: 'usage_error' }, value);
  }
});

// ── attachment downloads and visibility (a member's own login with write) ────────────────

const ATTACHMENT = {
  id: 'trace-1',
  filename: '../trace dump.json',
  path: 'f/trace.json',
  mediaType: 'application/json',
};
const DOWNLOAD_PATH = `/api/artifacts/${ID}/versions/2/attachments/trace-1/download`;

function withAttachment() {
  struct.state.artifacts[0].versions[1].attachments = [ATTACHMENT];
  struct.state.blob = { bytes: Buffer.from('{"spans": 3}') };
  const calls = [];
  struct.state.api = async ({ method, path: requestPath, grant }) => {
    if (!grant) return undefined;
    calls.push(`${method} ${requestPath}`);
    if (method === 'GET' && requestPath === DOWNLOAD_PATH)
      return {
        body: { url: `${struct.origin()}/blob/trace?sig=short-lived`, expiresInSeconds: 60 },
      };
    return undefined;
  };
  return calls;
}

test('attachment saves the file from the signed link, without sending the Struct login there', async () => {
  const calls = withAttachment();
  const output = path.join(home, 'trace.json');
  const saved = await json(['agent', 'artifacts', 'attachment', ID, '2', 'trace-1', '-o', output]);
  assert.equal(saved.code, 0, saved.stderr);
  assert.deepEqual(saved.data, {
    artifactId: ID,
    version: 2,
    attachmentId: 'trace-1',
    mediaType: 'application/json',
    path: output,
    bytes: 12,
  });
  assert.equal(await readFile(output, 'utf8'), '{"spans": 3}');
  assert.equal((await stat(output)).mode & 0o777, 0o600);
  assert.deepEqual(calls, [`GET ${DOWNLOAD_PATH}`]);
  assert.deepEqual(struct.state.blobRequests, [{ path: '/blob/trace', authorization: undefined }]);

  // Without --output: the attachment's own name, never a directory part from the report.
  const cwd = path.join(home, 'downloads');
  await mkdir(cwd);
  const named = await runCli(['agent', 'artifacts', 'attachment', ID, '2', 'trace-1'], opts({ cwd }));
  assert.equal(named.code, 0, named.stderr);
  assert.deepEqual(await readdir(cwd), ['trace dump.json']);
  const again = await json(['agent', 'artifacts', 'attachment', ID, '2', 'trace-1'], { cwd });
  assert.equal(again.code, 1);
  assert.equal(again.data.error.code, 'file_exists');
});

test('attachment refuses an unknown attachment, a bad id and a failed download', async () => {
  const calls = withAttachment();
  const unknown = await json(['agent', 'artifacts', 'attachment', ID, '1', 'trace-1']);
  assert.equal(unknown.code, 1);
  assert.equal(unknown.data.error.code, 'not_found');
  const badId = await json(['agent', 'artifacts', 'attachment', ID, '2', '../etc']);
  assert.equal(badId.code, 2);
  const badVersion = await json(['agent', 'artifacts', 'attachment', ID, 'two', 'trace-1']);
  assert.equal(badVersion.code, 2);
  struct.state.blob = { status: 403 };
  const expired = await json([
    'agent',
    'artifacts',
    'attachment',
    ID,
    '2',
    'trace-1',
    '-o',
    path.join(home, 'x'),
  ]);
  assert.equal(expired.code, 1);
  assert.equal(expired.data.error.code, 'download_failed');
  assert.match(expired.data.error.message, /HTTP 403/);
  assert.deepEqual(calls, [`GET ${DOWNLOAD_PATH}`]);
});

test('attachment streams a large file, replaces with --force under a long name, and leaves no partial file', async () => {
  withAttachment();
  const big = Buffer.alloc(8 * 1024 * 1024, 7);
  struct.state.blob = { bytes: big };
  // A long but valid file name: the temporary file used by --force has a short name of its own.
  const dir = path.join(home, 'out');
  await mkdir(dir);
  const output = path.join(dir, `${'n'.repeat(240)}.json`);
  await writeFile(output, 'old', { mode: 0o644 });
  const forced = await json([
    'agent',
    'artifacts',
    'attachment',
    ID,
    '2',
    'trace-1',
    '-o',
    output,
    '--force',
  ]);
  assert.equal(forced.code, 0, forced.stderr);
  assert.equal(forced.data.bytes, big.length);
  assert.ok((await readFile(output)).equals(big));
  assert.equal((await stat(output)).mode & 0o777, 0o600);
  assert.deepEqual(await readdir(dir), [path.basename(output)]);

  // Cut off part way: download_failed, and neither a partial file nor a temporary one is left.
  struct.state.blob = { bytes: big, breakAfter: 1024 * 1024 };
  const partial = path.join(dir, 'partial.json');
  const broken = await json(['agent', 'artifacts', 'attachment', ID, '2', 'trace-1', '-o', partial]);
  assert.equal(broken.code, 1, broken.stderr);
  assert.equal(broken.data.error.code, 'download_failed');
  assert.match(broken.data.error.message, /short-lived/);
  const brokenForce = await json([
    'agent',
    'artifacts',
    'attachment',
    ID,
    '2',
    'trace-1',
    '-o',
    output,
    '--force',
  ]);
  assert.equal(brokenForce.data.error.code, 'download_failed');
  assert.deepEqual(await readdir(dir), [path.basename(output)]);
  assert.ok((await readFile(output)).equals(big), 'a failed --force download keeps the old file');
});

/** Two saved logins (no STRUCT_TOKEN): Demo, then Acme, which is selected. */
async function twoLogins() {
  const login = { home, server: struct.origin(), env: {} };
  for (const workspace of ['t-demo', 't-acme']) {
    struct.state.approve = workspace;
    const name = struct.state.workspaces[workspace].name;
    const output = await loginApproving(['--no-browser', '--org', name], login);
    assert.equal(output.code, 0, output.stderr);
  }
  return {
    run: (args) => json(args, { env: {} }),
    switchTo: async (name) => {
      const output = await runCli(['orgs', 'switch', name, '--json'], login);
      assert.equal(output.code, 0, output.stderr);
    },
  };
}

test('attachment and visibility keep the login they started with when another terminal switches', async () => {
  const cli = await twoLogins();
  struct.state.artifacts[0].versions[1].attachments = [ATTACHMENT];
  struct.state.blob = { bytes: Buffer.from('{}') };
  const seen = [];
  let switched = false;
  // The command's first call reads the report; another terminal switches workspace meanwhile.
  struct.state.beforeArtifactRead = async ({ method, grant }) => {
    seen.push([method, 'artifact', grant.workspace]);
    if (!switched) {
      switched = true;
      await cli.switchTo('DemoCo');
    }
  };
  struct.state.api = async ({ method, path: requestPath, grant }) => {
    seen.push([method, requestPath.split('/').slice(4).join('/'), grant?.workspace]);
    if (method === 'GET' && requestPath === DOWNLOAD_PATH)
      return {
        body: { url: `${struct.origin()}/blob/trace?sig=short-lived`, expiresInSeconds: 60 },
      };
    if (method === 'PUT') {
      const mine = struct.state.artifacts[1];
      return {
        body: { ...mine, url: 'x', version: { ...mine.versions[0], version: 1, attachments: [] } },
      };
    }
    return undefined;
  };
  const saved = await cli.run([
    'agent',
    'artifacts',
    'attachment',
    ID,
    '2',
    'trace-1',
    '-o',
    path.join(home, 't.json'),
  ]);
  assert.equal(saved.code, 0, saved.stderr);
  await cli.switchTo('Acme');
  switched = false;
  const shared = await cli.run(['agent', 'artifacts', 'visibility', OTHER, 'team']);
  assert.equal(shared.code, 0, shared.stderr);
  assert.ok(seen.length >= 4, JSON.stringify(seen));
  assert.ok(
    seen.every(([, , workspace]) => workspace === 't-acme'),
    JSON.stringify(seen)
  );
});

test('visibility sends the reviewed latest version and updatedAt, and keeps Struct refusals', async () => {
  const bodies = [];
  let answer = null;
  struct.state.api = async ({ method, path: requestPath, body, grant }) => {
    if (!grant || method !== 'PUT' || requestPath !== `/api/artifacts/${OTHER}/visibility`)
      return undefined;
    bodies.push(body);
    if (answer) return answer;
    const mine = struct.state.artifacts[1];
    return {
      body: {
        ...mine,
        visibility: body.visibility,
        url: 'x',
        version: { ...mine.versions[0], version: 1, attachments: [] },
      },
    };
  };
  const shared = await runCli(['agent', 'artifacts', 'visibility', OTHER, 'team'], opts());
  assert.equal(shared.code, 0, shared.stderr);
  assert.equal(shared.stdout, 'Shared with your team from version 1.\n');
  const pinned = await json([
    'agent',
    'artifacts',
    'visibility',
    OTHER,
    'private',
    '--expected-version',
    '1',
  ]);
  assert.equal(pinned.code, 0);
  assert.equal(pinned.data.visibility, 'private');
  assert.deepEqual(bodies, [
    { visibility: 'team', expectedVersion: 1, expectedUpdatedAt: '2026-10-02T10:30:00Z' },
    { visibility: 'private', expectedVersion: 1, expectedUpdatedAt: '2026-10-02T10:30:00Z' },
  ]);

  answer = { status: 409, body: { detail: 'Review the latest version' } };
  const changed = await json(['agent', 'artifacts', 'visibility', OTHER, 'team']);
  assert.equal(changed.code, 1);
  assert.equal(changed.data.error.code, 'artifact_changed');
  answer = { status: 404, body: { detail: 'Artifact not found' } };
  const notOwner = await json(['agent', 'artifacts', 'visibility', OTHER, 'team']);
  assert.equal(notOwner.data.error.code, 'not_found');
  const badLevel = await json(['agent', 'artifacts', 'visibility', OTHER, 'public']);
  assert.equal(badLevel.code, 2);
  assert.equal(bodies.length, 4);
});

test('a full disk is reported as a local file error, a broken transfer as download_failed; neither leaves a file', async () => {
  const { saveDownload } = await import('../dist/commands/artifacts.js');
  const { CliError } = await import('../dist/cli/runtime.js');
  const { open } = await import('node:fs/promises');
  const { Readable, Writable } = await import('node:stream');
  const dir = path.join(home, 'saves');
  await mkdir(dir);
  const transferFailed = () => new CliError('download_failed', 'transfer failed');
  const signal = new AbortController().signal;
  const body = () => Readable.from([Buffer.alloc(64 * 1024, 1), Buffer.alloc(64 * 1024, 2)]);

  // The disk fills up while writing: the file stream fails with ENOSPC.
  const probe = await open(path.join(dir, 'probe'), 'w');
  const FileHandle = Object.getPrototypeOf(probe);
  await probe.close();
  const realCreate = FileHandle.createWriteStream;
  FileHandle.createWriteStream = function full() {
    return new Writable({
      write(_chunk, _encoding, callback) {
        callback(
          Object.assign(new Error('ENOSPC: no space left on device, write'), {
            code: 'ENOSPC',
            syscall: 'write',
          })
        );
      },
    });
  };
  try {
    for (const force of [false, true]) {
      await assert.rejects(
        saveDownload(path.join(dir, 'full.json'), body(), force, signal, transferFailed),
        (err) => {
          assert.equal(err.code, 'file_write_failed');
          assert.match(err.message, /no space left on device/);
          assert.match(err.message, /full\.json/);
          return true;
        }
      );
    }
  } finally {
    FileHandle.createWriteStream = realCreate;
  }

  // The source breaks part way: the transfer failed, not the disk.
  const broken = new Readable({ read() {} });
  broken.push(Buffer.alloc(1024, 3));
  setImmediate(() => broken.destroy(new Error('socket hang up')));
  await assert.rejects(
    saveDownload(path.join(dir, 'broken.json'), broken, false, signal, transferFailed),
    (err) => err.code === 'download_failed'
  );

  assert.deepEqual((await readdir(dir)).sort(), ['probe']);
  // A healthy transfer still saves every byte.
  assert.equal(
    await saveDownload(path.join(dir, 'ok.json'), body(), false, signal, transferFailed),
    128 * 1024
  );
});

test('Ctrl-C during a download removes what was written and keeps an existing file', async () => {
  const { startCli } = await import('./helpers/fixture.mjs');
  withAttachment();
  struct.state.blob = { bytes: Buffer.alloc(4096, 5), stallAfter: 1024 };
  const dir = path.join(home, 'interrupted');
  await mkdir(dir);

  /** Start the download, wait until its file exists on disk, then send the signal. */
  async function interrupt(args, signal, written) {
    const run = startCli([...args, '--json'], opts());
    const until = Date.now() + 10_000;
    while (!(await readdir(dir)).some(written)) {
      assert.ok(Date.now() < until, 'the download never started writing');
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    run.child.kill(signal);
    return run.done;
  }

  const output = path.join(dir, 'trace.json');
  const stopped = await interrupt(
    ['agent', 'artifacts', 'attachment', ID, '2', 'trace-1', '-o', output],
    'SIGINT',
    (name) => name === 'trace.json'
  );
  assert.equal(stopped.code, 1, stopped.stderr);
  assert.deepEqual(JSON.parse(stopped.stdout).error, {
    code: 'cancelled',
    message: 'Download cancelled. No file was saved.',
  });
  assert.deepEqual(await readdir(dir), []);

  // With --force over an existing file: SIGTERM removes the temporary file; the old file stays.
  await writeFile(output, 'old contents');
  const forced = await interrupt(
    ['agent', 'artifacts', 'attachment', ID, '2', 'trace-1', '-o', output, '--force'],
    'SIGTERM',
    (name) => name.startsWith('.struct-')
  );
  assert.equal(forced.code, 1, forced.stderr);
  assert.equal(JSON.parse(forced.stdout).error.code, 'cancelled');
  assert.match(JSON.parse(forced.stdout).error.message, /existing file was left as it was/);
  assert.deepEqual(await readdir(dir), ['trace.json']);
  assert.equal(await readFile(output, 'utf8'), 'old contents');

  // The next run is not blocked by a leftover file.
  struct.state.blob = { bytes: Buffer.from('{"spans": 3}') };
  const again = await json([
    'agent',
    'artifacts',
    'attachment',
    ID,
    '2',
    'trace-1',
    '-o',
    path.join(dir, 'new.json'),
  ]);
  assert.equal(again.code, 0, again.stderr);
});

// ── saving reports and versions (a member's own login with write) ─────────────────────────

const writes = () => struct.state.artifactWrites;

test('create saves the Markdown as a new team report with a fresh idempotency key', async () => {
  const file = path.join(home, 'report.md');
  await writeFile(file, '# Checkout failures\n\nThe card processor timed out.\n');
  const created = await json([
    'agent',
    'artifacts',
    'create',
    '--title',
    '  Checkout failures  ',
    '--file',
    file,
  ]);
  assert.equal(created.code, 0, created.stderr);
  assert.equal(created.data.version.version, 1);
  assert.equal(created.data.version.title, 'Checkout failures');
  assert.equal(created.data.visibility, 'team');
  assert.equal(created.data.kind, 'investigation');
  const [first] = writes();
  assert.deepEqual(Object.keys(first.body).sort(), [
    'idempotencyKey',
    'kind',
    'markdown',
    'title',
    'visibility',
  ]);
  assert.equal(first.body.markdown, '# Checkout failures\n\nThe card processor timed out.\n');
  assert.equal(first.body.title, 'Checkout failures');
  assert.match(first.body.idempotencyKey, /^[A-Za-z0-9_-]{1,128}$/);

  // Each run is a new report: a new key, never the last one.
  const text = await runCli(
    [
      'agent',
      'artifacts',
      'create',
      '--title',
      'Rollout plan',
      '--file',
      '-',
      '--kind',
      'plan',
      '--private',
    ],
    opts({ stdin: '# Plan\n' })
  );
  assert.equal(text.code, 0, text.stderr);
  const second = writes()[1].body;
  assert.equal(second.kind, 'plan');
  assert.equal(second.visibility, 'private');
  assert.equal(second.markdown, '# Plan\n');
  assert.notEqual(second.idempotencyKey, first.body.idempotencyKey);
  assert.match(
    text.stdout,
    /^Created report "Rollout plan" \(n0{30}4, plan, private\)\.\nhttp:\/\/127\.0\.0\.1:\d+\/artifacts\/n0{30}4\n$/
  );
});

test('append saves a version over --expected-version, keeping the latest title unless --title', async () => {
  const file = path.join(home, 'v3.md');
  await writeFile(file, '# Corrected again\n');
  const appended = await json([
    'agent',
    'artifacts',
    'append',
    ID,
    '--file',
    file,
    '--expected-version',
    '2',
  ]);
  assert.equal(appended.code, 0, appended.stderr);
  assert.equal(appended.data.version.version, 3);
  const [write] = writes();
  assert.equal(write.action, 'append');
  assert.equal(write.id, ID);
  assert.equal(write.body.title, 'Checkout failures, corrected');
  assert.equal(write.body.expectedVersion, 2);
  assert.equal(write.body.markdown, '# Corrected again\n');
  assert.match(write.body.idempotencyKey, /^[A-Za-z0-9_-]{1,128}$/);

  const titled = await runCli(
    [
      'agent',
      'artifacts',
      'append',
      ID,
      '--file',
      file,
      '--expected-version',
      '3',
      '--title',
      'Checkout failures, final',
    ],
    opts()
  );
  assert.equal(titled.code, 0, titled.stderr);
  assert.equal(writes()[1].body.title, 'Checkout failures, final');
  assert.match(titled.stdout, /^Saved version 4 of report "Checkout failures, final" \(a{32},/);

  // A version saved meanwhile: refused, and the CLI says how to recover.
  const stale = await json(['agent', 'artifacts', 'append', ID, '--file', file, '--expected-version', '3']);
  assert.equal(stale.code, 1);
  assert.equal(stale.data.error.code, 'artifact_changed');
  assert.equal(
    stale.data.error.message,
    `The artifact changed. Read the latest version before writing again. \`struct --mode cloud --server ${struct.origin()} agent artifacts show\` reads the latest version.`
  );
  assert.equal(struct.state.artifacts[0].versions.length, 4);
});

test('append to a report shared from private needs --expected-visibility team, never inferred', async () => {
  const file = path.join(home, 'shared.md');
  await writeFile(file, '# Shared now\n');
  // Written privately as version 1, then shared from version 1.
  Object.assign(struct.state.artifacts[1], { visibility: 'team', sharedFromVersion: 1 });

  const unconfirmed = await json([
    'agent',
    'artifacts',
    'append',
    OTHER,
    '--file',
    file,
    '--expected-version',
    '1',
  ]);
  assert.equal(unconfirmed.code, 1);
  assert.deepEqual(unconfirmed.data.error, {
    code: 'artifact_audience_changed',
    message: `Nothing was saved: this report is shared with your team, so the new version would be too. Check who can read it with \`struct --mode cloud --server ${struct.origin()} agent artifacts show ${OTHER}\`, then pass --expected-visibility team to confirm.`,
  });
  assert.equal(writes()[0].body.expectedVisibility, undefined);

  const confirmed = await json([
    'agent',
    'artifacts',
    'append',
    OTHER,
    '--file',
    file,
    '--expected-version',
    '1',
    '--expected-visibility',
    'team',
  ]);
  assert.equal(confirmed.code, 0, JSON.stringify(confirmed.data));
  assert.equal(confirmed.data.version.version, 2);
  assert.equal(writes()[1].body.expectedVisibility, 'team');

  // Made private again after it was reviewed as shared: refused, and nothing saved.
  struct.state.artifacts[1].visibility = 'private';
  struct.state.artifacts[1].sharedFromVersion = null;
  const moved = await json([
    'agent',
    'artifacts',
    'append',
    OTHER,
    '--file',
    file,
    '--expected-version',
    '2',
    '--expected-visibility',
    'team',
  ]);
  assert.equal(moved.data.error.code, 'artifact_audience_changed');
  assert.match(moved.data.error.message, /^Nothing was saved: the report is no longer team\./);
  assert.equal(struct.state.artifacts[1].versions.length, 2);

  // A private report appends with or without it.
  const plain = await json([
    'agent',
    'artifacts',
    'append',
    OTHER,
    '--file',
    file,
    '--expected-version',
    '2',
  ]);
  assert.equal(plain.code, 0, JSON.stringify(plain.data));

  const badChoice = await json([
    'agent',
    'artifacts',
    'append',
    OTHER,
    '--file',
    file,
    '--expected-version',
    '3',
    '--expected-visibility',
    'public',
  ]);
  assert.equal(badChoice.code, 2);
  assert.equal(writes().length, 4);
});

test("a proxy's 502 or 504 after a write was stored says to check first and never resends", async () => {
  const file = path.join(home, 'lost.md');
  await writeFile(file, '# Lost answer\n');
  for (const status of [502, 504]) {
    struct.state.artifactLostAfterWrite = status;
    const before = struct.state.artifacts.length;
    const created = await json(['agent', 'artifacts', 'create', '--title', 'Lost', '--file', file]);
    assert.equal(created.code, 1);
    assert.deepEqual(created.data.error, {
      code: 'server_error',
      message: `Struct answered HTTP ${status} without saying whether it saved. Struct may still have saved the report: check with \`struct --mode cloud --server ${struct.origin()} agent artifacts list\` before trying again.`,
    });
    assert.equal(struct.state.artifacts.length, before + 1);

    const versions = struct.state.artifacts[0].versions.length;
    const appended = await json([
      'agent',
      'artifacts',
      'append',
      ID,
      '--file',
      file,
      '--expected-version',
      String(versions),
    ]);
    assert.match(
      appended.data.error.message,
      new RegExp(
        `may still have saved the report: check with \`struct --mode cloud --server ${struct.origin()} agent artifacts versions ${ID}\` before trying again\\.$`
      )
    );
    assert.equal(struct.state.artifacts[0].versions.length, versions + 1);
  }
  // A JSON detail that isn't one of Struct's refusals says nothing about the save either.
  for (const lost of [
    { status: 500, detail: 'Internal Server Error' },
    { status: 502, detail: 'Bad gateway' },
  ]) {
    struct.state.artifactLostAfterWrite = lost;
    const before = struct.state.artifacts.length;
    const created = await json(['agent', 'artifacts', 'create', '--title', 'Lost', '--file', file]);
    assert.equal(created.code, 1);
    assert.equal(created.data.error.code, 'server_error');
    assert.match(created.data.error.message, /may still have saved the report/);
    assert.equal(struct.state.artifacts.length, before + 1);
  }
  // Each command sent its write once.
  assert.equal(writes().length, 6);
});

test('a report from a pipe that never closes is refused once it is too long', async () => {
  const open = startCli(['agent', 'artifacts', 'create', '--title', 'Big', '--file', '-', '--json'], {
    ...opts(),
    stdin: 'x'.repeat(2_100_000),
    keepStdinOpen: true,
  });
  const piped = await open.done;
  assert.equal(piped.code, 2, piped.stderr);
  assert.match(JSON.parse(piped.stdout).error.message, /at most 500,000 characters/);
  assert.deepEqual(writes(), []);
});

test('a read-only login, a refusal and a lost answer have stable codes', async () => {
  const file = path.join(home, 'r.md');
  await writeFile(file, '# R\n');
  struct.state.artifactStatus = 403;
  struct.state.artifactBody = {
    detail: { code: 'write_login_required', message: 'This login can only read.' },
  };
  const readOnly = await json(['agent', 'artifacts', 'create', '--title', 'R', '--file', file]);
  assert.equal(readOnly.code, 4);
  assert.equal(readOnly.data.error.code, 'write_login_required');

  struct.state.artifactBody = null;
  const refused = await json([
    'agent',
    'artifacts',
    'append',
    ID,
    '--file',
    file,
    '--expected-version',
    '1',
  ]);
  assert.equal(refused.code, 1);
  assert.equal(refused.data.error.code, 'forbidden');
  assert.match(refused.data.error.message, /a member's own login/);

  struct.state.artifactStatus = 404;
  const off = await json(['agent', 'artifacts', 'create', '--title', 'R', '--file', file]);
  assert.equal(off.data.error.code, 'not_found');
  assert.equal(off.data.error.message, 'Struct is not saving new reports in this workspace.');

  struct.state.artifactStatus = 503;
  struct.state.artifactBody = {
    detail: 'Artifact creation is temporarily unavailable. Please retry.',
  };
  const unavailable = await json(['agent', 'artifacts', 'create', '--title', 'R', '--file', file]);
  assert.deepEqual(unavailable.data.error, {
    code: 'server_error',
    message: 'Artifact creation is temporarily unavailable. Please retry.',
  });

  struct.state.artifactStatus = null;
  const closed = await startStruct();
  const origin = closed.origin();
  await closed.close();
  const lost = await json(['agent', 'artifacts', 'create', '--title', 'R', '--file', file], {
    server: origin,
  });
  assert.equal(lost.code, 1);
  assert.equal(lost.data.error.code, 'network_error');
  assert.match(
    lost.data.error.message,
    /Struct may still have saved the report: check with `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent artifacts list` before trying again\./
  );
});

for (const [args, stdin] of [
  [['agent', 'artifacts', 'create', '--file', '-'], '# x\n'],
  [['agent', 'artifacts', 'create', '--title', ' ', '--file', '-'], '# x\n'],
  [['agent', 'artifacts', 'create', '--title', 'x'.repeat(256), '--file', '-'], '# x\n'],
  [['agent', 'artifacts', 'create', '--title', 'T'], ''],
  [['agent', 'artifacts', 'create', '--title', 'T', '--file', '-'], ' \n\n'],
  [['agent', 'artifacts', 'create', '--title', 'T', '--file', '-', '--kind', 'memo'], '# x\n'],
  [['agent', 'artifacts', 'create', '--title', 'T', '--file', '/nonexistent/report.md'], ''],
  [['agent', 'artifacts', 'append', ID, '--file', '-'], '# x\n'],
  [['agent', 'artifacts', 'append', ID, '--file', '-', '--expected-version', '0'], '# x\n'],
  [['agent', 'artifacts', 'append', ID, '--expected-version', '2'], ''],
  [['agent', 'artifacts', 'append', '../oauth/revoke', '--file', '-', '--expected-version', '2'], '# x\n'],
]) {
  test(`${args.slice(1).join(' ').slice(0, 80)} is a usage error that sends nothing`, async () => {
    const { code, data } = await json(args, { stdin });
    assert.equal(code, 2, JSON.stringify(data));
    assert.ok(!struct.state.requests.some((r) => r.path.startsWith('/api/artifacts')));
    assert.deepEqual(writes(), []);
  });
}

test('a report longer than Struct keeps is refused before sending', async () => {
  const { code, data } = await json(['agent', 'artifacts', 'create', '--title', 'Big', '--file', '-'], {
    stdin: 'x'.repeat(500_001),
  });
  assert.equal(code, 2);
  assert.match(data.error.message, /at most 500,000 characters/);
  assert.deepEqual(writes(), []);
});
