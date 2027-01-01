import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let server, home, calls;
const prefix = '/api/observations';
const compiler = { languageVersion: 'sil/1', normalizationVersion: 'sil-normalized/1', artifactFormat: 'sil-artifact/1' };
const scope = { id: 'scope-1', serviceName: 'checkout', environment: 'local', headRevision: 1, baselineRevision: 1, readyRevision: null };
const receipt = { id: 'pub-1', draftId: 'draft-1', scopeId: 'scope-1', publicationRevision: 2, targetRevision: 2, publicationStatus: 'published', publishedAt: '2026-11-19T19:58:00.123100Z' };
const draft = { id: 'draft-1', scopeId: scope.id, serviceName: scope.serviceName, environment: scope.environment,
  target: { kind: 'baseline' }, expectedTargetRevision: 1,
  operations: [{ kind: 'stopObservation', observationId: 'job' }], definitions: [],
  validation: { compiler, validatedAgainstRevision: 1, findings: [] } };

beforeEach(async () => {
  server = await startStruct();
  server.state.envTokens = { 'at-test': 't-example' };
  home = await tempHome();
  calls = [];
});
afterEach(async () => { await server.close(); await removeHome(home); });

function routes(handlers) {
  server.state.api = async (request) => {
    calls.push(request);
    return handlers[`${request.method} ${request.path}`]?.(request);
  };
}
async function run(args, { json = true, stdin } = {}) {
  const output = await runCli(['observations', ...args, ...(json ? ['--json'] : [])], {
    home, server: server.origin(), env: { STRUCT_TOKEN: 'at-test', STRUCT_PROMPT_DISABLED: '1' }, stdin,
  });
  if (json) assert.equal(output.lines.length, 1, output.stdout + output.stderr);
  return { ...output, data: json ? JSON.parse(output.lines[0]) : null };
}

test('scopes finds a scope by service and environment with a read request', async () => {
  routes({ [`GET ${prefix}/scopes`]: () => ({ body: { scopes: [scope] } }) });
  const response = await run(['scopes']);
  assert.equal(response.code, 0, response.stderr);
  assert.deepEqual(response.data.scopes, [scope]);
  assert.equal(calls.length, 1);
});

test('scopes can include and identify archived pairs', async () => {
  const hidden = { ...scope, archiveVersion: 1, archivedAt: '2026-12-07T17:12:00Z' };
  routes({ [`GET ${prefix}/scopes`]: ({ query }) => {
    assert.equal(query.get('includeArchived'), 'true');
    return { body: { scopes: [hidden] } };
  } });
  const output = await run(['scopes', '--include-archived'], { json: false });
  assert.equal(output.code, 0, output.stderr);
  assert.match(output.stdout, /checkout {2}local {2}scope-1 {2}\(archived\)/);
});

test('archive-scope confirms explicitly and sends the scope state it read without retrying a conflict', async () => {
  const archiveVersion = 2;
  routes({
    [`GET ${prefix}/scopes/scope-1`]: () => ({ body: { ...scope, archiveVersion } }),
    [`PUT ${prefix}/scopes/scope-1/archive`]: ({ body }) => {
      assert.deepEqual(body, { expectedHeadRevision: scope.headRevision, expectedArchiveVersion: archiveVersion });
      return { status: 409, body: { detail: { code: 'scope_archive_conflict', message: 'Read the scope again.' } } };
    },
  });
  const withoutPrompt = await run(['archive-scope', 'scope-1']);
  assert.equal(withoutPrompt.data.error.code, 'prompt_required');
  assert.deepEqual(calls.map((call) => call.method), ['GET']);
  calls.length = 0;

  const conflicted = await run(['archive-scope', 'scope-1', '--yes']);
  assert.equal(conflicted.code, 1);
  assert.equal(conflicted.data.error.code, 'scope_archive_conflict');
  assert.deepEqual(calls.map((call) => call.method), ['GET', 'PUT']);
});

test('validate sends exact SIL text including duplicate keys and numeric spelling to the server', async () => {
  const document = '{"v":1.0,"v":1}';
  routes({ [`POST ${prefix}/validate`]: ({ body }) => {
    assert.equal(body.document, document);
    return { body: { valid: false, compiler, diagnostics: [{ code: 'duplicate_key', stage: 'parse', message: 'Repeated key', line: 1, column: 10 }] } };
  } });
  const output = await run(['validate', '--file', '-'], { stdin: document });
  assert.equal(output.code, 1);
  assert.equal(output.data.error.code, 'sil_refused');
  assert.equal(output.data.error.diagnostics[0].code, 'duplicate_key');
  assert.equal(calls.length, 1);
});

test('validate prints compatibility warnings without refusing a valid document', async () => {
  const diagnostic = { code: 'index_step_requires_sdk', stage: 'semantic', message: 'Older SDKs may skip this Observation.' };
  routes({ [`POST ${prefix}/validate`]: () => ({
    body: { valid: true, compiler, observationCount: 1, diagnostics: [diagnostic] },
  }) });
  const output = await run(['validate', '--file', '-'], { stdin: '{}', json: false });
  assert.equal(output.code, 0, output.stderr);
  assert.match(output.stdout, /Valid SIL: 1 observation/);
  assert.match(output.stdout, /index_step_requires_sdk: Older SDKs may skip this Observation/);
});

test('draft accepts a separate raw document and returns a bounded summary, not all definitions', async () => {
  const input = join(home, 'draft.json');
  await writeFile(input, JSON.stringify({ serviceName: 'checkout', environment: 'local', target: { kind: 'baseline' }, expectedTargetRevision: 0, operations: [{ kind: 'addObservation', observationId: 'job' }] }));
  routes({ [`POST ${prefix}/drafts`]: ({ body }) => {
    assert.equal(body.document, '{"number":1.00}');
    assert.equal(body.expectedTargetRevision, 0);
    return { status: 201, body: { ...draft, definitions: [{ definitionId: 'def-1' }], validation: { ...draft.validation, findings: Array.from({ length: 250 }, () => ({ code: 'advisory', message: 'Review' })) } } };
  } });
  const output = await run(['draft', '--file', input, '--document', '-'], { stdin: '{"number":1.00}' });
  assert.equal(output.code, 0);
  assert.equal(output.data.operationCount, 1);
  assert.equal(output.data.definitionCount, 1);
  assert.equal(output.data.operations, undefined);
  assert.equal(output.data.definitions, undefined);
  assert.equal(output.data.validation.findings.length, 100);
  assert.equal(output.data.validation.findingsOmitted, 150);
  assert.equal(calls.length, 1);
});

test('SIL input rejects malformed UTF-8 from files and stdin before validation or draft creation', async () => {
  const malformed = Buffer.concat([Buffer.from('{"literal":"'), Buffer.from([0xff]), Buffer.from('"}')]);
  const badFile = join(home, 'invalid-utf8.json');
  const requestFile = join(home, 'draft.json');
  await writeFile(badFile, malformed);
  await writeFile(requestFile, JSON.stringify({ serviceName: 'checkout', environment: 'local', target: { kind: 'baseline' }, expectedTargetRevision: 0, operations: [] }));
  for (const source of [badFile, '-']) {
    for (const args of [
      ['validate', '--file', source],
      ['draft', '--file', requestFile, '--document', source],
      ['draft', '--file', source],
    ]) {
      const output = await run(args, { stdin: malformed });
      assert.equal(output.code, 2);
      assert.equal(output.data.error.code, 'invalid_utf8');
    }
  }
  assert.equal(calls.length, 0);
});

test('SIL input preserves a UTF-8 BOM for the server compiler to decide', async () => {
  const document = '\uFEFF{"version":"sil/1"}';
  routes({ [`POST ${prefix}/validate`]: ({ body }) => {
    assert.equal(body.document, document);
    return { body: { valid: false, compiler, diagnostics: [] } };
  } });
  const output = await run(['validate', '--file', '-'], { stdin: Buffer.from(document) });
  assert.equal(output.data.error.code, 'sil_refused');
  assert.equal(calls.length, 1);
});

test('diff and observation status request only one bounded page and preserve its cursor', async () => {
  routes({
    [`GET ${prefix}/drafts/draft-1/diff`]: ({ query }) => {
      assert.equal(query.get('cursor'), 'pinned+cursor=');
      assert.equal(query.get('limit'), '2');
      return { body: { draftId: 'draft-1', comparedToRevision: 1, baselineRevision: 1, expectedTargetRevision: 1, summary: { added: 0, changed: 0, removed: 0 }, changes: [], nextCursor: 'more' } };
    },
    [`GET ${prefix}/scopes/scope-1/observations`]: () => ({ body: { scopeId: 'scope-1', revision: 1, observations: [], nextCursor: 'next' } }),
  });
  const diff = await run(['diff', 'draft-1', '--cursor', 'pinned+cursor=', '--limit', '2']);
  assert.equal(diff.code, 0, diff.stdout);
  assert.equal(diff.data.nextCursor, 'more');
  const observations = await run(['status', 'scope-1', '--observations']);
  assert.equal(observations.code, 0);
  assert.equal(observations.data.nextCursor, 'next');
  assert.equal(calls.length, 2);
});

test('publish and status keep publication, artifact readiness and installation distinct', async () => {
  routes({
    [`POST ${prefix}/drafts/draft-1/publish`]: () => ({ body: receipt }),
    [`GET ${prefix}/scopes/scope-1`]: () => ({ body: scope }),
    [`GET ${prefix}/scopes/scope-1/publications/2`]: () => ({ body: { publication: receipt, deliveryStatus: 'preparing', artifactId: null } }),
  });
  const one = await run(['publish', 'draft-1']);
  const two = await run(['publish', 'draft-1']);
  assert.deepEqual(one.data, two.data);
  const status = await run(['status', 'scope-1']);
  assert.equal(status.data.readyRevision, null);
  const text = await run(['status', 'scope-1', '--revision', '2'], { json: false });
  assert.match(text.stdout, /Artifact: preparing/);
  assert.match(text.stdout, /SDK installation is not confirmed/);
});

test('the publish receipt runs an explicit read that compares head and fresh evidence', async () => {
  const live = {
    scope: { ...scope, headRevision: 2, readyRevision: 2 },
    since: '2026-11-19T19:54:00Z', artifactReady: true,
    summary: { total: 4, delivering: 4, unhealthy: 0, noDataYet: 0, artifactPending: 0, stopped: 0 },
    observations: [
      { observationId: 'new', status: 'delivering', traceCount: 1, lastSeenAt: '2026-11-19T19:58:00.123900Z' },
      { observationId: 'earlier', status: 'delivering', traceCount: 1, lastSeenAt: '2026-11-19T19:58:00.123Z' },
      { observationId: 'old', status: 'delivering', logCount: 1, lastSeenAt: receipt.publishedAt },
      { observationId: 'metric', status: 'delivering', metricsSeen: ['test.count'], metricsTruncated: true },
    ],
  };
  routes({
    [`POST ${prefix}/drafts/draft-1/publish`]: () => ({ body: receipt }),
    [`GET ${prefix}/scopes/scope-1/publications/2`]: () => ({ body: { publication: receipt, deliveryStatus: 'ready' } }),
    [`GET ${prefix}/scopes/scope-1/verify`]: ({ query }) => {
      assert.equal(query.get('since_seconds'), '300');
      return { body: live };
    },
  });
  const published = await run(['publish', 'draft-1']);
  assert.equal(calls.length, 1);
  const { argv } = published.data.verification;
  assert.deepEqual(argv, ['struct', '--mode', 'cloud', '--server', server.origin(), 'observations', 'verify', 'scope-1', '--revision', '2', '--since', '5m', '--json']);
  const checked = await runCli(argv.slice(1), { home, server: server.origin(), env: { STRUCT_TOKEN: 'at-test' } });
  assert.equal(checked.code, 0, checked.stderr);
  assert.deepEqual(calls.map(({method}) => method), ['POST', 'GET', 'GET']);
  const { publicationComparison, ...current } = JSON.parse(checked.stdout);
  assert.deepEqual(current, live);
  assert.equal(publicationComparison.matchesHead, true);
  assert.equal(publicationComparison.windowStartsAfterPublication, false);
  assert.equal(publicationComparison.evidenceTruncated, true);
  assert.deepEqual(publicationComparison.observations.map(row => row.lastTraceOrLogAfterPublication), [true, false, false, null]);

  live.scope.headRevision = 3;
  live.observations[0].activationExpectation = 'awaiting_code';
  live.since = '2026-11-19T20:58:00.123101+01:00';
  const superseded = await run(argv.slice(6, -1));
  assert.equal(superseded.data.publicationComparison.matchesHead, false);
  assert.equal(superseded.data.observations[0].activationExpectation, 'awaiting_code');
  assert.equal(superseded.data.publicationComparison.windowStartsAfterPublication, true);
  const text = await run(argv.slice(6, -1), { json: false });
  assert.match(text.stdout, /head changed/);
  assert.match(text.stdout, /old: no newer trace or log confirmed/);
  assert.match(text.stdout, /metric: no newer trace or log confirmed/);
  assert.doesNotMatch(text.stdout, /new: no newer trace/);
});

test('invalid and missing publication revisions stop before the telemetry read', async () => {
  routes({
    [`GET ${prefix}/scopes/scope-1/publications/2`]: () => ({ status: 404, body: { detail: { code: 'publication_not_found', message: 'No publication.' } } }),
  });
  assert.equal((await run(['verify', 'scope-1', '--revision', '0'])).code, 2);
  const absent = await run(['verify', 'scope-1', '--revision', '2']);
  assert.equal(absent.data.error.code, 'publication_not_found');
  assert.equal(calls.length, 1);
});

for (const selfHosted of [false, true]) {
  test(`successful stop returns runnable verification in the ${selfHosted ? 'self-hosted' : 'Cloud'} CLI`, async () => {
    const token = 'sk-open-0123456789abcdef0123456789abcdef';
    server.state.envTokens = { [token]: 't-example' };
    const options = { home, server: server.origin(), env: { STRUCT_TOKEN: token }, selfHosted };
    routes({
      [`GET ${prefix}/scopes/scope-1`]: () => ({ body: scope }),
      [`POST ${prefix}/drafts`]: ({ body }) => {
        assert.deepEqual(body.operations, draft.operations);
        return { status: 201, body: draft };
      },
      [`POST ${prefix}/drafts/draft-1/publish`]: () => ({ body: receipt }),
      [`GET ${prefix}/scopes/scope-1/publications/2`]: () => ({ body: { publication: receipt, deliveryStatus: 'ready' } }),
      [`GET ${prefix}/scopes/scope-1/verify`]: ({ query }) => {
        assert.equal(query.get('since_seconds'), '300');
        assert.equal(query.get('observation_id'), 'job');
        return { body: {
          scope: { ...scope, headRevision: 2, readyRevision: 2 }, since: receipt.publishedAt, artifactReady: true,
          summary: { total: 1, stopped: 1, delivering: 0, unhealthy: 0, artifactPending: 0, noDataYet: 0 },
          observations: [{ observationId: 'job', enabled: false, status: 'stopped', lastSeenAt: null }],
        } };
      },
    });
    const stop = await runCli(['observations', 'stop', 'job', '--scope', 'scope-1', '--expected-revision', '1', '--json'], options);
    assert.equal(stop.code, 0, stop.stderr + stop.stdout);
    const { verification, ...original } = JSON.parse(stop.stdout);
    assert.deepEqual(original, receipt);
    assert.deepEqual(calls.map(c => c.method), ['GET', 'POST', 'POST']);
    assert.match(verification.guidance, /does not prove fleet withdrawal/);
    const checked = await runCli([...verification.argv.slice(1), '--observation', 'job'], options);
    assert.equal(checked.code, 0, checked.stderr + checked.stdout);
    const { observations, publicationComparison } = JSON.parse(checked.stdout);
    assert.equal(observations[0].status, 'stopped');
    assert.equal(publicationComparison.observations[0].lastTraceOrLogAfterPublication, null);
    assert.equal(publicationComparison.windowStartsAfterPublication, false);
    assert.match(publicationComparison.guidance, /Neither counts nor timestamps.*prove withdrawal/);
    assert.deepEqual(calls.map(c => c.method), ['GET', 'POST', 'POST', 'GET', 'GET']);
  });
}

for (const [failure, expectedCode] of [['busy', 'publication_busy'], ['lost', 'network_error']]) {
test(`stop preserves its draft for recovery after a ${failure} publication response`, async () => {
  let published = false;
  routes({
    [`GET ${prefix}/scopes/scope-1`]: () => ({ body: scope }),
    [`POST ${prefix}/drafts`]: ({ body }) => {
      assert.deepEqual(body, { serviceName: 'checkout', environment: 'local', target: { kind: 'baseline' }, expectedTargetRevision: 1, operations: [{ kind: 'stopObservation', observationId: 'job' }] });
      return { status: 201, body: draft };
    },
    [`POST ${prefix}/drafts/draft-1/publish`]: () => {
      if (published) return { body: receipt };
      published = true;
      return failure === 'lost' ? { drop: true } : { status: 503, body: { detail: { code: 'publication_busy', message: 'Retry the same draft.' } } };
    },
  });
  const output = await run(['stop', 'job', '--scope', 'scope-1', '--expected-revision', '1']);
  assert.equal(output.code, 1);
  assert.equal(output.data.error.code, expectedCode);
  assert.equal(output.data.error.draftId, 'draft-1');
  assert.match(output.data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ observations publish draft-1/);
  assert.equal(calls.length, 3); // No automatic redraft, rebase or publication retry.
  const recovered = await run(['publish', output.data.error.draftId]);
  assert.equal(recovered.code, 0);
  const { verification, ...original } = recovered.data;
  assert.deepEqual(original, receipt);
  assert.deepEqual(verification.argv.slice(5, 8), ['observations', 'verify', 'scope-1']);
  assert.equal(calls.filter((call) => call.path.endsWith('/drafts')).length, 1);
});
}

const SOURCE = '{"at":{"event":"return"},"capture":{"zero":{"read":{"literal":-0.0},"type":"float"},"big":{"read":{"literal":9007199254740993},"type":"int"}},"emit":{"event":{"name":"job.run"}},"target":{"module":"acme.jobs","symbol":"run"},"when":{"gt":[{"field":"rows"},100]}}';
const content = (source) => ({ contentDigest: 'sha256:abc', languageVersion: '0.1.0', runtime: 'python', definition: { when: { gt: [{ field: 'rows' }, 100] } }, source });
const detail = {
  scope,
  observation: {
    observationId: 'jobs/run.slow', overlayId: null, incarnation: 'inc-1', enabled: true, stopSerial: 0, baselineRevision: 1, description: 'Slow job runs.',
    versions: [
      { definitionId: 'def_overlay', description: 'triage', content: content(SOURCE.replace('100', '1')) },
      { definitionId: 'def_base', description: null, content: content(SOURCE) },
    ],
    memberships: [
      { token: 'm1', definitionId: 'def_overlay', owner: { kind: 'overlay', overlayId: 'debug' }, retirementGeneration: 0, description: 'triage' },
      { token: 'm2', definitionId: 'def_base', owner: { kind: 'baseline' }, retirementGeneration: 0, description: null },
    ],
  },
  overlays: [{
    overlayId: 'debug', revision: 1, expiresAt: '2026-11-24T18:00:00Z', expiryGeneration: 0, endedAt: null,
    previewId: null,
  }],
};

test('show reads one observation by its encoded ID and returns every version with its exact source', async () => {
  const path = `${prefix}/scopes/scope-1/observations/jobs%2Frun.slow`;
  routes({ [`GET ${path}`]: ({ rawPath }) => {
    assert.equal(rawPath, path);
    return { body: detail };
  } });
  const output = await run(['show', 'jobs/run.slow', '--scope', 'scope-1']);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(output.data, detail);
  // Text survives the JSON round trip; a JSON parser would turn -0.0 into 0 and round the integer.
  assert.equal(output.data.observation.versions[1].content.source, SOURCE);
  assert.ok(output.lines[0].includes(JSON.stringify(SOURCE)));
  assert.equal(calls.length, 1);

  const text = await run(['show', 'jobs/run.slow', '--scope', 'scope-1'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /jobs\/run\.slow in checkout \/ local \(scope scope-1\): enabled\./);
  assert.match(text.stdout, /Overlay debug: revision 1, expires 2026-11-24T18:00:00Z\./);
  assert.match(text.stdout, /Version 1 of 2: def_overlay \(overlay debug\) — triage/);
  assert.match(text.stdout, /Version 2 of 2: def_base \(baseline\)\n {2}0\.1\.0, runtime python\n/);
  assert.ok(text.stdout.includes(`  ${SOURCE}\n`));
  assert.match(text.stdout, /draft setVersions\nfor that owner/);
});

test('show --json prints the server text, so definition numbers a JavaScript parser would change survive', async () => {
  const literals = ['9007199254740993', '1.0', '-0.0', '9223372036854775807', '-9223372036854775808', '100.0', '5e-324'];
  const definition = `{"capture":{${literals.map((literal, index) => `"v${index}":{"read":{"literal":${literal}}}`).join(',')}}}`;
  const parsed = JSON.parse(JSON.stringify(detail));
  parsed.observation.versions[1].content.definition = '__definition__';
  // Pretty-printed with line breaks between tokens, as another server encoder might send it.
  const raw = JSON.stringify(parsed, null, 2).replace('"__definition__"', definition);
  assert.ok(raw.includes(definition));
  routes({ [`GET ${prefix}/scopes/scope-1/observations/job`]: () => ({ raw }) });
  const output = await run(['show', 'job', '--scope', 'scope-1']);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(output.lines[0], raw.replace(/\n/g, ''));
  for (const literal of literals) assert.ok(output.lines[0].includes(`:${literal}}`), literal);
  assert.equal(output.data.observation.versions[1].content.source, SOURCE);

  const text = await run(['show', 'job', '--scope', 'scope-1'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.ok(text.stdout.includes(`  ${SOURCE}\n`));
});

test('show preserves preview metadata in JSON and labels previews in text', async () => {
  const previewId = 'preview-draft-1-1';
  const overlays = [{
    ...detail.overlays[0], overlayId: previewId, previewId, expiresAt: '2026-11-26T01:05:00Z',
  }];
  const lookalikes = [{ ...detail.overlays[0], overlayId: 'preview-draft-1-2' }];
  routes({
    [`GET ${prefix}/scopes/scope-1/observations/preview-job`]: () => ({ body: { ...detail, overlays } }),
    [`GET ${prefix}/scopes/scope-1/observations/lookalike`]: () => ({ body: { ...detail, overlays: lookalikes } }),
  });
  const args = ['show', 'preview-job', '--scope', 'scope-1'];
  const json = await run(args);
  assert.equal(json.code, 0, json.stderr);
  assert.deepEqual(json.data.overlays, overlays);

  const text = await run(args, { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Overlay preview-draft-1-1 \(preview\): revision 1, expires 2026-11-26T01:05:00Z\./);

  const ordinary = await run(['show', 'lookalike', '--scope', 'scope-1'], { json: false });
  assert.equal(ordinary.code, 0, ordinary.stderr);
  assert.match(ordinary.stdout, /Overlay preview-draft-1-2: revision 1, expires 2026-11-24T18:00:00Z\./);
});

test('diff and publish name an overlay revision and its deadline change, never a baseline', async () => {
  const before = { overlayId: 'triage-a', revision: 3, expiresAt: '2026-11-24T23:37:48Z', expiryGeneration: 2, endedAt: null };
  const page = (overlayBefore, overlayAfter, expectedTargetRevision) => ({ body: {
    draftId: 'draft-1', scopeId: 'scope-1', comparedToRevision: 12, baselineRevision: 9, expectedTargetRevision,
    overlayBefore, overlayAfter, findings: [], summary: { added: 0, changed: 0, removed: 0 }, changes: [], nextCursor: null,
  } });
  let answer;
  routes({
    [`GET ${prefix}/drafts/draft-1/diff`]: () => answer,
    [`POST ${prefix}/drafts/draft-1/publish`]: () => ({ body: answer }),
  });

  answer = page(before, { ...before, revision: 4, expiresAt: '2026-11-25T00:00:00Z', expiryGeneration: 3 }, 3);
  const expiry = await run(['diff', 'draft-1'], { json: false });
  assert.equal(expiry.code, 0, expiry.stderr);
  assert.match(expiry.stdout, /comparing head 12, baseline 9; expects overlay triage-a revision 3\.\n/);
  assert.match(expiry.stdout, /Overlay triage-a: revision 3, expires 2026-11-24T23:37:48Z -> revision 4, expires 2026-11-25T00:00:00Z\./);

  answer = page(before, { ...before, revision: 4, endedAt: '2026-11-24T23:00:00Z' }, 3);
  const ended = await run(['diff', 'draft-1'], { json: false });
  assert.match(ended.stdout, /Overlay triage-a: revision 3, expires 2026-11-24T23:37:48Z -> revision 4, ended 2026-11-24T23:00:00Z\./);

  answer = page(null, { ...before, revision: 1 }, 0);
  const created = await run(['diff', 'draft-1'], { json: false });
  assert.match(created.stdout, /expects overlay triage-a revision 0\.\nOverlay triage-a: none -> revision 1, expires /);

  answer = page(null, null, 9);
  const baseline = await run(['diff', 'draft-1'], { json: false });
  assert.match(baseline.stdout, /comparing head 12, baseline 9; expects baseline 9\.\nWhole draft/);
  assert.doesNotMatch(baseline.stdout, /Overlay/);

  answer = { ...receipt, publicationRevision: 13, targetRevision: 4, expiresAt: '2026-11-24T23:37:48Z' };
  const overlayReceipt = await run(['publish', 'draft-1'], { json: false });
  assert.match(overlayReceipt.stdout, /publication 13, overlay revision 4\.\n/);
  answer = { ...receipt, expiresAt: null };
  const baselineReceipt = await run(['publish', 'draft-1'], { json: false });
  assert.match(baselineReceipt.stdout, /publication 2, baseline 2\.\n/);
});

test('diff counts the whole draft and reads named observations field by field with repeated query keys', async () => {
  const change = { observationId: 'job', operation: 'setVersions', before: { enabled: true, description: 'd', versions: [{ definitionId: 'def_a', description: null }] }, after: { enabled: true, description: 'd', versions: [{ definitionId: 'def_b', description: null }] }, findings: [] };
  routes({
    [`GET ${prefix}/drafts/draft-1/diff`]: () => ({ body: { draftId: 'draft-1', scopeId: 'scope-1', comparedToRevision: 1, baselineRevision: 1, expectedTargetRevision: 1, findings: [], summary: { added: 2, changed: 1, removed: 0 }, changes: [change], nextCursor: null } }),
    [`GET ${prefix}/drafts/draft-1/diff/observations`]: ({ query }) => {
      assert.deepEqual(query.getAll('observationId'), ['job', 'not.in.draft']);
      assert.equal([...query.keys()].length, 2);
      return { body: { draftId: 'draft-1', scopeId: 'scope-1', comparedToRevision: 1, missing: ['not.in.draft'], changes: [{ ...change, contentChanges: [{ beforeDefinitionId: 'def_a', afterDefinitionId: 'def_b', fields: [{ path: ['when'], before: '{"gt":[{"field":"rows"},100]}', after: '{"gt":[{"field":"rows"},5]}' }, { path: ['on', 0, 'when'], before: null, after: '{"lt":[1,2]}' }] }] }] } };
    },
  });
  const list = await run(['diff', 'draft-1'], { json: false });
  assert.equal(list.code, 0, list.stderr);
  assert.match(list.stdout, /Whole draft: 2 added, 1 changed, 0 removed\./);
  assert.match(list.stdout, /Field changes \(at most 50 observations a call\): struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ observations diff draft-1 --observation <observation-id>/);
  const detail = await run(['diff', 'draft-1', '--observation', 'job', '--observation', 'not.in.draft']);
  assert.equal(detail.code, 0, detail.stderr);
  assert.deepEqual(detail.data.missing, ['not.in.draft']);
  assert.equal(detail.data.changes[0].contentChanges[0].fields[0].after, '{"gt":[{"field":"rows"},5]}');
  const text = await run(['diff', 'draft-1', '--observation', 'job', '--observation', 'not.in.draft'], { json: false });
  assert.match(text.stdout, /job: setVersions\n {2}def_a -> def_b\n {4}when: \{"gt":\[\{"field":"rows"\},100\]\} -> \{"gt":\[\{"field":"rows"\},5\]\}\n {4}on\.0\.when: unset -> \{"lt":\[1,2\]\}/);
  assert.match(text.stdout, /Not in this draft: not\.in\.draft/);
});

test('show labels each owner of a shared definition with its own description', async () => {
  const shared = { ...detail, observation: { ...detail.observation, observationId: 'job',
    versions: [{ definitionId: 'def_shared', description: 'triage', content: content(SOURCE) }, { definitionId: 'def_shared', description: 'permanent', content: content(SOURCE) }],
    memberships: [
      { token: 'm1', definitionId: 'def_shared', owner: { kind: 'overlay', overlayId: 'debug' }, retirementGeneration: 0, description: 'triage' },
      { token: 'm2', definitionId: 'def_shared', owner: { kind: 'baseline' }, retirementGeneration: 0, description: 'permanent' },
    ] } };
  routes({ [`GET ${prefix}/scopes/scope-1/observations/job`]: () => ({ body: shared }) });
  const text = await run(['show', 'job', '--scope', 'scope-1'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Version 1 of 2: def_shared \(overlay debug\) — triage\n/);
  assert.match(text.stdout, /Version 2 of 2: def_shared \(baseline\) — permanent\n/);
  assert.doesNotMatch(text.stdout, /overlay debug, baseline/);
});

test('show bounds the ID in Unicode characters, as the server does', async () => {
  const id = '😀'.repeat(255);
  routes({ [`GET ${prefix}/scopes/scope-1/observations/${encodeURIComponent(id)}`]: () => ({ body: { ...detail, observation: { ...detail.observation, observationId: id } } }) });
  const output = await run(['show', id, '--scope', 'scope-1']);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(calls.length, 1);
  const tooLong = await run(['show', id + '😀', '--scope', 'scope-1']);
  assert.equal(tooLong.code, 2);
  assert.equal(tooLong.data.error.code, 'invalid_id');
  assert.equal(calls.length, 1);
});

test('diff --observation text shows separators and control characters as escapes and keeps findings', async () => {
  routes({ [`GET ${prefix}/drafts/draft-1/diff/observations`]: () => ({ body: { draftId: 'draft-1', scopeId: 'scope-1', comparedToRevision: 1, missing: [], changes: [
    { observationId: 'job', operation: 'setVersions', before: null, after: null, findings: [], contentChanges: [{ beforeDefinitionId: 'def_a', afterDefinitionId: 'def_b', fields: [{ path: ['emit', 'event', 'name'], before: '"a\u2028b\u001b"', after: '"a b\u001b"' }] }] },
    { observationId: 'ghost', operation: 'stopObservation', before: null, after: null, findings: [{ code: 'observation_not_found', message: 'No observation ghost.' }], contentChanges: [] },
  ] } }) });
  const text = await run(['diff', 'draft-1', '--observation', 'job', '--observation', 'ghost'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.ok(text.stdout.includes('emit.event.name: "a\\u2028b\\u001b" -> "a b\\u001b"\n'), text.stdout);
  assert.match(text.stdout, /ghost: stopObservation\nobservation_not_found: No observation ghost\.\n {2}No version content changes\./);
});

test('diff --observation keeps the server refusal for more than 50 observations', async () => {
  routes({ [`GET ${prefix}/drafts/draft-1/diff/observations`]: () => ({ status: 400, body: { detail: { code: 'too_many_observations', message: 'Ask for at most 50 observations at a time.', diagnostics: [], problems: [] } } }) });
  const output = await run(['diff', 'draft-1', ...Array.from({ length: 51 }, (_, i) => ['--observation', `o${i}`]).flat()]);
  assert.equal(output.code, 1);
  assert.equal(output.data.error.code, 'too_many_observations');
  assert.equal(calls.length, 1);
});

test('show keeps the server code for a missing observation or an unreadable definition', async () => {
  for (const [status, code] of [[404, 'observation_not_found'], [404, 'scope_not_found'], [500, 'definition_unreadable']]) {
    calls = [];
    routes({ [`GET ${prefix}/scopes/scope-1/observations/job`]: () => ({ status, body: { detail: { code, message: 'Refused.', diagnostics: [], problems: [] } } }) });
    const output = await run(['show', 'job', '--scope', 'scope-1']);
    assert.equal(output.code, 1);
    assert.equal(output.data.error.code, code);
    assert.equal(calls.length, 1);
  }
});

test('write, stale and compiler refusals retain server codes and bounded diagnostics', async () => {
  for (const [status, code] of [[403, 'write_login_required'], [409, 'target_revision_stale'], [503, 'sil_compiler_unavailable']]) {
    calls = [];
    routes({ [`POST ${prefix}/drafts/draft-1/publish`]: () => ({ status, body: { detail: { code, message: 'Refused.', problems: [{ code: 'already_stopped', message: 'Already stopped.', observationId: 'job' }] } } }) });
    const output = await run(['publish', 'draft-1']);
    assert.equal(output.code, status === 403 ? 4 : 1);
    assert.equal(output.data.error.code, code);
    assert.equal(output.data.error.draftId, 'draft-1');
    assert.equal(calls.length, 1);
  }
});

test('path traversal, conflicting options and unsafe numeric revisions fail before a request', async () => {
  for (const args of [
    ['publish', '../scopes'], ['diff', 'draft-1/publish'], ['status', 'scope-1', '--limit', '1'],
    ['status', 'scope-1', '--observations', '--revision', '1'], ['diff', 'draft-1', '--limit', '501'],
    ['stop', 'job', '--scope', 'scope-1', '--expected-revision', '9007199254740993'],
    ['draft', '--file', '-', '--document', '-'],
    ['show', '..', '--scope', 'scope-1'], ['show', '.', '--scope', 'scope-1'], ['show', '', '--scope', 'scope-1'],
    ['diff', 'draft-1', '--observation', 'job', '--limit', '5'], ['diff', 'draft-1', '--observation', 'job', '--cursor', 'c'],
    ['show', 'x'.repeat(256), '--scope', 'scope-1'], ['show', 'job', '--scope', '../drafts'], ['show', 'job'],
  ]) {
    const output = await run(args);
    assert.equal(output.code, 2, JSON.stringify({ args, output }));
  }
  const unsafe = await run(['draft', '--file', '-'], { stdin: '{"expectedTargetRevision":9007199254740993}' });
  assert.equal(unsafe.code, 2);
  assert.equal(calls.length, 0);
});

test('verify reads live delivery, artifact readiness, metricsSeen, health issues, truncation, and observability gating', async () => {
  server.state.featureFlags = ['observability'];
  const payload = {
    scope: { ...scope, headRevision: 2, baselineRevision: 2, readyRevision: 2 },
    since: '2026-11-19T19:00:00Z',
    artifactReady: true,
    summary: { total: 2, delivering: 1, unhealthy: 1, noDataYet: 0, artifactPending: 0, stopped: 0 },
    processHealthIssues: [
      {
        streamId: 's1',
        conditionKey: 'config:poll',
        observationId: null,
        reason: 'configuration_forbidden',
        code: 'http_403',
        processSequence: 1,
        overflowCount: 0,
        lastSeenAt: '2026-11-19T19:57:00Z',
      },
    ],
    observations: [
      {
        observationId: 'refunds.settled',
        enabled: true,
        status: 'delivering',
        traceCount: 0,
        logCount: 12,
        metricsSeen: ['refunds.settled.count'],
        metricsTruncated: false,
        lastSeenAt: '2026-11-19T19:59:00Z',
        healthIssues: [],
      },
      {
        observationId: 'refunds.broken',
        enabled: true,
        status: 'unhealthy',
        activationExpectation: 'awaiting_code',
        traceCount: 0,
        logCount: 0,
        metricsSeen: [],
        metricsTruncated: false,
        lastSeenAt: null,
        healthIssues: [
          {
            streamId: 's1',
            conditionKey: 'obs:refunds.broken',
            observationId: 'refunds.broken',
            reason: 'incompatible',
            code: 'parameter_not_found',
            detailCode: 'missing_argument',
            detail: 'No order_id argument is available because this target is implemented in native code. Watch the calling Python function instead.',
            processSequence: 3,
            overflowCount: 0,
            lastSeenAt: '2026-11-19T19:58:00Z',
          },
        ],
      },
    ],
    healthTruncated: true,
    truncated: true,
  };
  routes({
    [`GET ${prefix}/scopes/scope-1/verify`]: (request) => {
      assert.equal(request.query.get('since_seconds'), '7200');
      assert.equal(request.query.get('observation_id'), 'refunds.settled');
      return { body: payload };
    },
  });

  const jsonRes = await run(['verify', 'scope-1', '--since', '2h', '--observation', 'refunds.settled']);
  assert.equal(jsonRes.code, 0, jsonRes.stderr);
  assert.deepEqual(jsonRes.data, payload);

  const textRes = await run(['verify', 'scope-1', '--since', '2h', '--observation', 'refunds.settled'], { json: false });
  assert.equal(textRes.code, 0, textRes.stderr);
  assert.match(textRes.stdout, /Artifact: ready/);
  assert.match(textRes.stdout, /Process health issues:/);
  assert.match(textRes.stdout, /refunds\.broken\s+unhealthy\s+awaiting_code/);
  assert.match(textRes.stdout, /refunds\.settled\s+delivering\s+-/);
  assert.match(textRes.stdout, /awaiting_code: published for code that may not be deployed yet, so target_pending is expected/);
  assert.match(textRes.stdout, /configuration_forbidden/);
  assert.match(textRes.stdout, /refunds\.settled\.count/);
  assert.match(textRes.stdout, /incompatible\/parameter_not_found/);
  assert.ok(textRes.stdout.includes(`missing_argument: ${payload.observations[1].healthIssues[0].detail}`));
  assert.match(textRes.stdout, /SDK health reports exceeded/);
  assert.match(textRes.stdout, /Results truncated/);

  // Without the expectation, as an older server answers.
  delete payload.observations[1].activationExpectation;
  const older = await run(['verify', 'scope-1', '--since', '2h', '--observation', 'refunds.settled'], { json: false });
  assert.equal(older.code, 0, older.stderr);
  assert.match(older.stdout, /refunds\.broken\s+unhealthy\s+-\s/);
  assert.doesNotMatch(older.stdout, /current_code|awaiting_code|undefined/);

  // 429 rate-limit preserves retryAfterSeconds metadata alongside diagnostics.
  server.state.envTokens = { 'at-test': 't-acme' };
  routes({
    [`GET ${prefix}/scopes/scope-1/verify`]: () => ({
      status: 429,
      headers: { 'Retry-After': '2' },
      body: { detail: { code: 'telemetry_query_rate_limited', message: 'Slow down.' } },
    }),
  });
  const limited = await run(['verify', 'scope-1']);
  assert.equal(limited.code, 1);
  assert.equal(limited.data.error.code, 'telemetry_query_rate_limited');
  assert.equal(limited.data.error.retryAfterSeconds, 2);
});

test('switch commands are removed and status requires a scope ID before any request', async () => {
  routes({});
  for (const args of [['off', '--reason', 'x'], ['on'], ['status'], ['status', '--observations'], ['status', '--revision', '1']]) {
    const output = await run(args);
    assert.equal(output.code, 2, `${args.join(' ')}: ${output.stderr}`);
  }
  assert.equal(calls.length, 0);
});

test('history lists one page across the workspace or a scope and keeps its filters on the next page', async () => {
  const actor = { kind: 'mcp_client', channel: 'mcp', userId: 'user_1', clientId: 'c1', clientName: 'Claude Code' };
  const entries = [
    { kind: 'publication', id: 'pub-2', at: '2026-11-24T10:02:11Z', actor, scopeId: 'scope-1', serviceName: 'checkout',
      environment: 'production', target: { kind: 'overlay', id: 'debug' }, revision: 14, targetRevision: 2, draftId: 'draft-2',
      operations: { counts: { addObservation: 2 }, observationIds: ['a', 'b'], observationIdsOmitted: 0 } },
    { kind: 'draft', id: 'draft-1', at: '2026-11-24T10:00:00Z', actor: { kind: 'person', channel: 'web', userId: 'user_2' },
      scopeId: 'scope-1', serviceName: 'checkout', environment: 'production', target: { kind: 'baseline' },
      expectedTargetRevision: 1, draftId: 'draft-1',
      operations: { counts: { addObservation: 1 }, observationIds: ['a'], observationIdsOmitted: 0 } },
  ];
  routes({ [`GET ${prefix}/history`]: ({ query }) => ({ body: query.get("scopeId")
    ? { entries: [entries[0]], nextCursor: null }
    : { entries, nextCursor: 'next-1' } }) });
  const all = await run(['history', '--limit', '2']);
  assert.equal(all.code, 0, all.stderr);
  assert.deepEqual(all.data, { entries, nextCursor: 'next-1' });
  assert.deepEqual(Object.fromEntries(calls[0].query), { limit: '2' });

  const text = await run(['history', '--limit', '2'], { json: false });
  assert.match(text.stdout, /revision 14 checkout \/ production overlay debug by mcp_client\/mcp user_1 \(Claude Code, self-declared\); addObservation 2/);
  assert.match(text.stdout, /draft draft-1, unpublished checkout \/ production baseline by person\/web user_2; addObservation 1/);
  assert.match(text.stdout, /More: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ observations history --cursor next-1 --limit 2/);

  const scoped = await run(['history', 'scope-1', '--drafts', '--cursor', 'c-1']);
  assert.equal(scoped.code, 0, scoped.stderr);
  assert.deepEqual(Object.fromEntries(calls[2].query), { scopeId: 'scope-1', includeDrafts: 'true', cursor: 'c-1', limit: '100' });
  assert.equal((await run(['history', '../x'])).data.error.code, 'invalid_id');
  assert.equal(calls.length, 3);
});

test('preview starts a counting copy for --for and preview-status reads its counts', async () => {
  const preview = { previewId: 'preview-draft-1-1', draftId: 'draft-1', scopeId: 'scope-1', serviceName: 'checkout',
    environment: 'local', publication: receipt, expiresAt: '2026-11-24T10:05:00Z',
    observations: [{ previewObservationId: 'observation_preview.draft-1.1.slow', sourceObservationId: 'slow', outputs: ['/emit/event'] }] };
  const status = { previewId: preview.previewId, draftId: 'draft-1', scopeId: 'scope-1', status: 'counting', final: false,
    publishedAt: '2026-11-24T10:00:00Z', expiresAt: preview.expiresAt, endedAt: null, finalizesAt: '2026-11-24T10:10:00Z',
    processesReporting: 2, outputs: [{ observationId: 'slow', output: '/emit/event', record: 'event', matches: 1800,
      matchesPerSecond: 20, processes: 2 }], complete: true, notes: [],
    processes: [{ serviceName: 'checkout', instanceId: 'pod-a', matches: 900, matchesPerSecond: 10, windowSeconds: 90,
      lastCollectionAt: '2026-11-24T10:01:30Z' }],
    unavailable: [{ streamId: 'stream-1', observationId: 'slow', reason: 'refused', code: 'capacity',
      detailCode: 'hook_limit', detail: 'No hook slots left' }] };
  routes({
    [`POST ${prefix}/drafts/draft-1/preview`]: () => ({ body: preview }),
    [`GET ${prefix}/previews/preview-draft-1-1`]: () => ({ body: status }),
  });
  const started = await run(['preview', 'draft-1', '--for', '15m']);
  assert.equal(started.code, 0, started.stderr);
  assert.deepEqual(started.data, preview);
  assert.match((await run(['preview', 'draft-1'], { json: false })).stdout, /slow: counts \/emit\/event/);
  assert.deepEqual(calls[0].body, { durationSeconds: 900 });
  assert.deepEqual((await run(['preview', 'draft-1'])).data, preview);
  assert.deepEqual(calls[1].body, { durationSeconds: 300 });
  for (const bad of ['30s', '16m', '5h']) {
    assert.equal((await run(['preview', 'draft-1', '--for', bad])).data.error.code, 'invalid_duration');
  }
  const text = await run(['preview-status', 'preview-draft-1-1'], { json: false });
  assert.match(text.stdout, /hook_limit: No hook slots left/);
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Counting: 2 process\(es\) reporting; not final until 2026-11-24T10:10:00Z/);
  assert.match(text.stdout, /Process checkout pod-a: 10\.00\/s, 900 matches over 90s, last collection 2026-11-24T10:01:30Z/);
  assert.match(text.stdout, /slow \/emit\/event \(event\): 20\.00\/s, 1800 matches from 2 process\(es\)/);
  assert.match(text.stdout, /Unavailable: slow on stream-1: refused \(capacity\)/);
  assert.equal((await run(['preview-status', '../x'])).data.error.code, 'invalid_id');
  assert.equal(calls.length, 4);
  Object.assign(status, { status: 'no_data_yet', processesReporting: 0, outputs: [], processes: [], complete: false });
  assert.match((await run(['preview-status', 'preview-draft-1-1'], { json: false })).stdout,
    /No counts received; incomplete: a read reached its row limit, so counts or health may be partial/);
  Object.assign(status, { complete: true });
  assert.match((await run(['preview-status', 'preview-draft-1-1'], { json: false })).stdout,
    /No counts received yet \(SDKs report every 60 seconds\); not final until 2026-11-24T10:10:00Z/);
});

test('preview-status keeps calls and coverage in JSON, and reads answers without them', async () => {
  const id = 'preview-draft-1-1';
  const common = { previewId: id, draftId: 'draft-1', scopeId: 'scope-1', final: false, complete: true,
    publishedAt: '2026-11-24T10:00:00Z', expiresAt: '2026-11-24T10:05:00Z', endedAt: null,
    finalizesAt: '2026-11-24T10:10:00Z', notes: [] };
  const counting = { ...common, status: 'counting', processesReporting: 3,
    outputs: [{ observationId: 'slow', output: '/emit/event', record: 'event', matches: 3, matchesPerSecond: 0.05,
      processes: 2 }],
    processes: [['pod-a', 3, 9, 'counted'], ['pod-b', 0, 4, 'reported_zero'], ['pod-c', 0, 0, 'unknown']].map(
      ([instanceId, matches, calls, coverage]) => ({ serviceName: 'checkout', instanceId, matches,
        matchesPerSecond: matches / 60, windowSeconds: 60, lastCollectionAt: '2026-11-24T10:01:00Z', calls, coverage })),
    coverage: { counted: 1, reportedZero: 1, unknown: 1, unavailable: 2 },
    unavailable: ['stream-1', 'stream-2'].map((streamId) => ({ streamId, observationId: 'slow', reason: 'refused',
      code: 'capacity' })) };
  const empty = { ...common, status: 'no_data_yet', processesReporting: 0, outputs: [], processes: [],
    coverage: { counted: 0, reportedZero: 0, unknown: 0, unavailable: 0 }, unavailable: [] };
  const older = ({ coverage: _totals, ...status }) => ({ ...status,
    processes: status.processes.map(({ calls: _calls, coverage: _coverage, ...process }) => process) });
  let body;
  routes({ [`GET ${prefix}/previews/${id}`]: () => ({ body }) });
  const read = async (answer) => {
    body = answer;
    const json = await run(['preview-status', id]);
    assert.equal(json.code, 0, json.stderr);
    assert.deepEqual(json.data, answer);
    const text = await run(['preview-status', id], { json: false });
    assert.equal(text.code, 0, text.stderr);
    return text.stdout;
  };
  const text = await read(counting);
  assert.match(text, /slow \/emit\/event \(event\): 0\.05\/s, 3 matches from 2 process\(es\)/);
  assert.match(text, /Process checkout pod-a: 0\.05\/s, 3 matches over 60s, last collection 2026-11-24T10:01:00Z/);
  assert.equal(await read(older(counting)), text);
  assert.equal(await read(older(empty)), await read(empty));
});

test('previews lists running previews and preview-stop ends one, idempotently', async () => {
  const startedBy = { kind: 'person', channel: 'cli', userId: 'user_1' };
  const summary = { previewId: 'preview-draft-1-1', draftId: 'draft-1', scopeId: 'scope-1', serviceName: 'checkout',
    environment: 'local', state: 'active', startedBy, publishedAt: '2026-11-24T10:00:00Z', expiresAt: '2026-11-24T10:05:00Z',
    endedAt: null, finalizesAt: '2026-11-24T10:10:00Z' };
  const stopped = { ...summary, state: 'ended', endedAt: '2026-11-24T10:02:00Z', finalizesAt: '2026-11-24T10:07:00Z', publication: receipt };
  let answer = stopped;
  routes({
    [`GET ${prefix}/previews`]: () => ({ body: { previews: [summary], truncated: true } }),
    [`POST ${prefix}/previews/preview-draft-1-1/stop`]: () => ({ body: answer }),
  });
  const listed = await run(['previews']);
  assert.equal(listed.code, 0, listed.stderr);
  assert.deepEqual(listed.data, { previews: [summary], truncated: true });
  assert.deepEqual(Object.fromEntries(calls[0].query), { limit: '100' });
  const text = await run(['previews', '--scope', 'scope-1', '--ended', '--limit', '5'], { json: false });
  assert.match(text.stdout, /preview-draft-1-1 active: checkout \/ local, draft draft-1, until 2026-11-24T10:05:00Z, started by person\/cli user_1/);
  assert.match(text.stdout, /More previews matched/);
  assert.deepEqual(Object.fromEntries(calls[1].query), { scopeId: 'scope-1', includeEnded: 'true', limit: '5' });
  assert.equal((await run(['previews', '--limit', '501'])).code, 2);
  assert.equal((await run(['previews', '--scope', '../x'])).data.error.code, 'invalid_id');

  const ended = await run(['preview-stop', 'preview-draft-1-1'], { json: false });
  assert.equal(ended.code, 0, ended.stderr);
  assert.match(ended.stdout, /Stopped preview preview-draft-1-1; SDKs remove it on a poll after the configuration is ready\./);
  assert.match(ended.stdout, /Check whether its counts are final after 2026-11-24T10:07:00Z: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ observations preview-status preview-draft-1-1/);
  answer = { ...stopped, publication: null };
  assert.match((await run(['preview-stop', 'preview-draft-1-1'], { json: false })).stdout,
    /Preview preview-draft-1-1 had already ended; nothing was published\./);
  assert.deepEqual((await run(['preview-stop', 'preview-draft-1-1'])).data, answer);
  assert.equal((await run(['preview-stop', '../x'])).data.error.code, 'invalid_id');
  assert.equal(calls.length, 5);
});


test('show --expectation reads baseline intent separately from enabled and raw ObservationDetail', async () => {
  const args = ['show', 'jobs/run.slow', '--scope', 'scope-1'];
  const marked = '[awaiting-code]\nSlow job runs.';
  for (const [description, overlayId, baselineRevision, expected] of [
    [marked, null, 1, 'awaiting_code'],
    [marked.replace('\n', '\r\n'), null, 1, 'awaiting_code'],
    [marked, 'debug', 0, 'current_code'],
    [marked, 'debug', 1, 'awaiting_code'],
    ['See ' + marked, null, 1, 'current_code'],
    ['Slow job runs.', null, 1, 'current_code'],
  ]) {
    const body = { ...detail, observation: { ...detail.observation, description, overlayId, baselineRevision, enabled: false } };
    routes({ [`GET ${prefix}/scopes/scope-1/observations/jobs%2Frun.slow`]: () => ({ body }) });
    const projected = await run([...args, '--expectation']);
    assert.equal(projected.code, 0, projected.stderr);
    assert.deepEqual(projected.data, {
      scopeId: 'scope-1', observationId: 'jobs/run.slow', enabled: false, activationExpectation: expected,
    });
    assert.deepEqual((await run(args)).data, body);
    const text = await run(args, { json: false });
    assert.equal(text.stdout.includes('Author expects future code'), expected === 'awaiting_code');
  }
});

const snapshotArgs = ['status', 'scope-1', '--snapshot'];
const snapshotRoute = `GET ${prefix}/scopes/scope-1/observations`;
const snapshotSource = '{"capture":[1.0,-0.0,9007199254740993]}';
const snapshotItem = {
  observationId: 'checkout.duration', enabled: true, baselineRevision: 3, description: 'Latency',
  overlayId: 'incident',
  versions: ['extra', 'new', 'old'].map((definitionId) => ({
    definitionId,
    content: { source: snapshotSource, contentDigest: definitionId, languageVersion: '0.1.0', runtime: 'node' },
  })),
  memberships: [
    { definitionId: 'extra', owner: { kind: 'overlay', overlayId: 'incident' } },
    { definitionId: 'new', owner: { kind: 'baseline' } },
    { definitionId: 'old', owner: { kind: 'baseline' } },
  ],
};
const snapshotPage = { scopeId: 'scope-1', revision: 4, observations: [snapshotItem] };

test('snapshot follows pinned pages and retains only enabled baseline definitions in offer order', async () => {
  const overlay = {
    ...snapshotItem, observationId: 'temporary', baselineRevision: 0,
    memberships: [{ definitionId: 'extra', owner: { overlayId: 'incident' } }],
    versions: snapshotItem.versions.slice(0, 1),
  };
  routes({ [snapshotRoute]: ({ query }) => {
    assert.equal(query.get('includeDefinitions'), 'true');
    assert.equal(query.get('limit'), '50');
    if (!query.has('cursor')) return { body: { ...snapshotPage, nextCursor: 'pinned+cursor=' } };
    assert.equal(query.get('cursor'), 'pinned+cursor=');
    return { body: { ...snapshotPage, observations: [
      { ...snapshotItem, observationId: 'checkout.second' },
      { ...snapshotItem, observationId: 'empty', memberships: undefined, versions: [] },
      { ...snapshotItem, observationId: 'paused', enabled: false }, overlay,
    ] } };
  } });
  const output = await run(snapshotArgs);
  assert.equal(output.code, 0, output.stdout);
  assert.equal(calls.length, 2);
  assert.deepEqual(output.data, {
    scopeId: 'scope-1', revision: 4,
    observations: ['checkout.duration', 'checkout.second'].map((observationId) => ({
      observationId, baselineRevision: 3, description: 'Latency', definitionIds: ['new', 'old'],
    })),
    definitions: snapshotItem.versions.slice(1).map(({ definitionId, content }) => ({ definitionId, ...content })),
    skipped: [
      { observationId: 'empty', reason: 'no_versions' },
      { observationId: 'paused', reason: 'stopped' },
      { observationId: 'temporary', reason: 'overlay_only' },
    ],
  });
});

test('snapshot fails atomically on stale cursors, inconsistent pages and missing definitions', async () => {
  const second = { ...snapshotItem, observationId: 'other' };
  for (const change of [
    { revision: 5 }, { scopeId: 'other' }, { observations: [snapshotItem] }, { observations: [] },
    { nextCursor: 'next' }, { observations: [{ ...second, memberships: [] }] },
    { observations: [{ ...second, versions: second.versions.map(({ definitionId }) => ({ definitionId })) }] },
    { observations: [{ ...second, versions: second.versions.map((v) => ({ ...v, content: { ...v.content, source: '{}' } })) }] },
    { stale: true },
  ]) {
    routes({ [snapshotRoute]: ({ query }) => {
      if (!query.has('cursor')) return { body: { ...snapshotPage, nextCursor: 'next' } };
      if (change.stale) return { status: 409, body: { detail: { code: 'cursor_stale', message: 'Retry.' } } };
      return { body: { ...snapshotPage, observations: [second], ...change } };
    } });
    const output = await run(snapshotArgs);
    assert.equal(output.code, 1, output.stdout);
    assert.deepEqual(Object.keys(output.data), ['error']);
    assert.equal(output.data.error.code, change.stale ? 'cursor_stale' : 'incomplete_snapshot');
    assert.equal(output.stdout.includes('checkout.duration'), false);
  }
});

test('snapshot distinguishes an empty scope and rejects conflicting options before reading', async () => {
  routes({ [snapshotRoute]: () => ({ body: { ...snapshotPage, revision: 0, observations: [] } }) });
  for (const flags of [['--observations'], ['--limit', '1'], ['--cursor', 'next'], ['--revision', '1']]) {
    assert.equal((await run([...snapshotArgs, ...flags])).code, 2);
  }
  assert.equal(calls.length, 0);
  const output = await run(snapshotArgs, { json: false });
  assert.equal(output.code, 0);
  assert.match(output.stdout, /head 0: 0 enabled baselines, 0 skipped/);
});

test('snapshot rejects malformed records without outputting partial definitions', async () => {
  const invalid = [
    null, { observationId: 2 }, { description: [] }, { baselineRevision: 0 },
    { memberships: [null, ...snapshotItem.memberships.slice(1)] },
    { versions: [null, ...snapshotItem.versions.slice(1)] },
    { memberships: undefined },
    ...[{ contentDigest: {} }, { runtime: undefined }, { languageVersion: false }].map((patch) => ({
      versions: snapshotItem.versions.map((v) => ({ ...v, content: { ...v.content, ...patch } })),
    })),
  ];
  for (const patch of invalid) {
    const item = patch === null ? null : { ...snapshotItem, ...patch };
    routes({ [snapshotRoute]: () => ({ body: { ...snapshotPage, observations: [item] } }) });
    const output = await run(snapshotArgs);
    assert.equal(output.code, 1);
    assert.equal(output.data.error.code, 'incomplete_snapshot');
    assert.deepEqual(Object.keys(output.data), ['error']);
  }
});

test('snapshot bounds the row count and UTF-8 bytes of unique definitions', async () => {
  const stopped = Array.from({ length: 10_001 }, (_, i) => ({
    observationId: String(i), enabled: false, baselineRevision: 1,
  }));
  const source = 'é'.repeat(512 * 1024);
  const large = Array.from({ length: 32 }, (_, i) => ({
    ...snapshotItem, observationId: String(i),
    memberships: [{ definitionId: String(i), owner: { kind: 'baseline' } }],
    versions: [{ definitionId: String(i), content: { ...snapshotItem.versions[1].content, source } }],
  }));
  for (const observations of [stopped, large]) {
    routes({ [snapshotRoute]: ({ query }) => {
      const start = Number(query.get('cursor'));
      const end = start + (observations === large ? 2 : 50);
      return { body: { ...snapshotPage, observations: observations.slice(start, end),
        nextCursor: end < observations.length ? String(end) : null } };
    } });
    const output = await run(snapshotArgs);
    assert.equal(output.code, 1);
    assert.equal(output.data.error.code, 'snapshot_too_large');
    assert.deepEqual(Object.keys(output.data), ['error']);
  }
});

const checkDefinition = (parameter) => ({
  target: { module: 'checkout/run.js', symbol: 'run' }, at: { event: 'enter' },
  capture: { limit: { read: `args['${parameter}']`, type: 'int' } },
  emit: { event: { name: 'checkout.duration', attributes: { count: { field: 'limit' } } } },
});

test('check reads one pinned baseline and reuses the same snapshot offline across refactors', async () => {
  const versions = ['limit', 'maxSteps', 'limit'].map((parameter, index) => {
    const { definitionId, content } = snapshotItem.versions[index];
    return { definitionId, content: { ...content, source: JSON.stringify(checkDefinition(parameter)) } };
  });
  const obs = { ...snapshotItem, versions, description: '[awaiting-code]\nLatency' };
  const single = { ...obs, observationId: 'single', versions: versions.slice(0, 2), memberships: obs.memberships.slice(0, 2) };
  const pages = [
    { ...snapshotPage, observations: [single], nextCursor: 'next' },
    { ...snapshotPage, observations: [obs, { ...obs, observationId: 'off', enabled: false }] },
  ];
  routes({ [snapshotRoute]: ({ query }) => ({ body: pages[query.get('cursor') === 'next' ? 1 : 0] }) });
  await writeFile(join(home, 'package.json'), '{"name":"checkout","type":"module"}');
  const source = (key) => writeFile(join(home, 'run.js'), `export function run(${key}) { return ${key}; }\nthrow Error("must never execute");`);
  await source('maxSteps');
  const pinned = await run(snapshotArgs);
  const live = await run(['check', '--root', home, '--scope', 'scope-1']);
  assert.equal(live.code, 0, live.stdout);
  assert.equal(live.data.revision, 4);
  assert.equal(live.data.advisory, true);
  assert.deepEqual(live.data.counts, { compatible: 2, incompatible: 0, unknown: 0, unsupported: 0, skipped: 1 });
  assert.equal(live.data.observations[0].activationExpectation, 'awaiting_code');
  assert.deepEqual(live.data.observations.map(o => o.selectedDefinitionId), ['new', 'new']);
  assert.equal(calls.length, 4);
  const offline = ['check', '--root', home, '--file', '-'];
  assert.deepEqual((await run(offline, { stdin: pinned.stdout })).data, live.data);
  await source('limit');
  const changed = await run(offline, { stdin: pinned.stdout });
  assert.equal(changed.code, 0);
  const [lost, fallback] = changed.data.observations;
  assert.equal(lost.status, 'incompatible');
  assert.equal(lost.selectedDefinitionId, undefined);
  assert.equal(fallback.selectedDefinitionId, 'old');
  assert.deepEqual(fallback.candidates.map(c => c.status), ['incompatible', 'compatible']);
  assert.equal(calls.length, 4);
});

test('check distinguishes empty scopes and unsupported targets from success', async () => {
  routes({ [snapshotRoute]: () => ({ body: { ...snapshotPage, observations: [] } }) });
  const empty = await run(['check', '--root', home, '--scope', scope.id], { json: false });
  assert.equal(empty.code, 0, empty.stderr);
  assert.match(empty.stdout, /No enabled Observations/);
  const input = { scopeId: scope.id, revision: 1, skipped: [],
    observations: [{ observationId: 'x', description: 'Test', baselineRevision: 1, definitionIds: ['first', 'second'] }],
    definitions: ['first', 'second'].map((definitionId, i) => ({
      definitionId, contentDigest: definitionId, languageVersion: '0.1.0', runtime: i ? 'python' : null, source: SOURCE,
    })),
  };
  const unknown = await run(['check', '--root', home, '--file', '-'], { stdin: JSON.stringify(input) });
  assert.equal(unknown.code, 0);
  assert.equal(unknown.data.counts.unsupported, 1);
  assert.equal(unknown.data.observations[0].selectedDefinitionId, undefined);
  assert.equal(calls.length, 1);
});

test('check preserves raw SIL and rejects malformed inputs before contacting Struct', async () => {
  routes({});
  const args = ['check', '--root', home];
  const file = [...args, '--file', '-'];
  const sil = `{"version":"0.1.0","runtime":"node","observations":[{"id":"order","description":"Test","versions":[{"definition":${snapshotSource.slice(0, -1)},"target":{"module":"checkout/run.js","symbol":"run"}}}]}]}`;
  const original = await run(file, { stdin: sil });
  const rounded = await run(file, { stdin: JSON.stringify(JSON.parse(sil)) });
  assert.equal(original.code, 0, original.stdout);
  assert.notEqual(original.data.observations[0].candidates[0].definitionId, rounded.data.observations[0].candidates[0].definitionId);
  for (const [arguments_, stdin] of [
    [args], [[...file, '--scope', scope.id], sil], [['check', '--root', join(home, 'missing'), '--scope', scope.id]],
    [file, '{broken'],
    [file, sil.replace('"definition"', '"retire_at":"2030-01-01T00:00:00Z","definition"')],
    [file, sil.replace('"id"', '"id":"same","id"')],
    [file, JSON.stringify({ scopeId: scope.id, revision: 1, skipped: [], definitions: [],
      observations: [{ observationId: 'x', description: 'Test', baselineRevision: 1, definitionIds: ['missing'] }] })],
  ]) {
    const output = await run(arguments_, { stdin });
    assert.equal(output.code, 2, output.stdout);
  }
  for (const value of ['{}', '[]']) {
    const stdin = '{"unused":0,"unused":' + value + ',"scopeId":"s","revision":0,"observations":[],"definitions":[],"skipped":[]}';
    const output = await run(file, { stdin });
    assert.equal(output.code, 2, output.stdout);
    assert.equal(output.data.error.code, 'invalid_check_input');
    assert.equal(output.data.observations, undefined);
  }
  assert.equal(calls.length, 0);
});
