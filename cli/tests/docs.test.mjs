import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));

function runOffline(args, env = {}) {
  return spawnSync(process.execPath, [cli, ...args], {
    env: {
      ...process.env,
      // Explicitly verify offline commands work even with an invalid STRUCT_API_URL and no HOME.
      STRUCT_MODE: 'cloud',
      STRUCT_API_URL: 'https://',
      HOME: '/nonexistent-struct-home',
      ...env,
    },
    encoding: 'utf8',
  });
}

test('struct quickstart works offline in text and json modes with human wrapper stripped', () => {
  const jsonRun = runOffline(['quickstart', '--json']);
  assert.equal(jsonRun.status, 0, jsonRun.stderr);
  const parsed = JSON.parse(jsonRun.stdout);
  assert.equal(parsed.topic, 'quickstart');
  assert.equal(parsed.title, 'Quickstart');
  assert.match(parsed.markdown, /Phase 0/);
  assert.ok(parsed.markdown.includes('struct docs plugin'));
  assert.ok(parsed.markdown.includes('struct-observability-LICENSE.txt'));
  assert.ok(
    parsed.markdown.includes('https://github.com/struct-dot-ai/agent-skills/releases/tag/struct-v0.6.0')
  );
  for (const skill of ['struct-setup', 'struct-debug']) {
    assert.ok(parsed.markdown.includes(skill), skill);
  }
  assert.doesNotMatch(parsed.markdown, /\bstruct-query\b/);
  assert.ok(parsed.markdown.includes('select **Investigate an alert**'));
  assert.ok(parsed.markdown.includes('use **Cover a merged PR**'));
  assert.match(parsed.markdown, /struct observations verify/);
  assert.match(parsed.markdown, /struct notification-groups test/);
  assert.match(parsed.markdown, /expiresAfterSeconds/);
  assert.match(parsed.markdown, /endOverlay/);
  assert.doesNotMatch(parsed.markdown, /<Visibility\s+for="humans">/);
  assert.doesNotMatch(parsed.markdown, /<SetupPrompt/);

  const textRun = runOffline(['quickstart']);
  assert.equal(textRun.status, 0, textRun.stderr);
  assert.match(textRun.stdout, /^# Quickstart/);
});

test('struct docs lists topics, resolves canonical slugs and aliases, and never echoes secret operands', () => {
  const listRun = runOffline(['docs', 'list', '--json']);
  assert.equal(listRun.status, 0, listRun.stderr);
  const list = JSON.parse(listRun.stdout);
  assert.ok(Array.isArray(list.topics) && list.topics.length >= 15);
  assert.ok(list.topics.some((t) => t.topic === 'observations'));
  assert.ok(list.topics.some((t) => t.topic === 'sil'));
  assert.ok(list.topics.some((t) => t.topic === 'plugin'));

  const noArg = runOffline(['docs', '--json']);
  assert.equal(noArg.status, 0);
  assert.deepEqual(JSON.parse(noArg.stdout), list);

  const byAlias = runOffline(['docs', 'sil-reference', '--json']);
  assert.equal(byAlias.status, 0, byAlias.stderr);
  const sil = JSON.parse(byAlias.stdout);
  assert.equal(sil.topic, 'sil');
  assert.match(sil.markdown, /"version": "0\.1\.0"/);

  const secret = 'sk-supersecret-credential-999';
  const unknownJson = runOffline(['docs', secret, '--json']);
  assert.equal(unknownJson.status, 1);
  const err = JSON.parse(unknownJson.stdout);
  assert.equal(err.error.code, 'unknown_topic');
  assert.ok(Array.isArray(err.error.topics));
  assert.doesNotMatch(unknownJson.stdout + unknownJson.stderr, /sk-supersecret-credential-999/);

  const unknownText = runOffline(['docs', secret]);
  assert.equal(unknownText.status, 1);
  assert.doesNotMatch(unknownText.stdout + unknownText.stderr, /sk-supersecret-credential-999/);
});

test('the offline plugin guide resolves both names and includes the marketplace commands', () => {
  const guide = runOffline(['docs', 'plugin', '--json']);
  assert.equal(guide.status, 0, guide.stderr);
  const { topic, sourceUrl, markdown } = JSON.parse(guide.stdout);
  assert.equal(topic, 'plugin');
  assert.equal(sourceUrl, 'https://docs.struct.ai/mcp/plugin');
  assert.match(markdown, /\bStruct plugin\b/);
  assert.doesNotMatch(markdown, /\bStruct (?:Observability|Agent)\b/);
  const lines = markdown.split('\n');
  for (const command of [
    '/plugin marketplace add struct-dot-ai/agent-skills',
    '/plugin install struct@struct-marketplace',
    'codex plugin marketplace add struct-dot-ai/agent-skills',
    'codex plugin add struct@struct-marketplace',
  ]) {
    assert.ok(lines.includes(command), command);
  }
  for (const skill of ['struct-setup', 'struct-debug']) {
    assert.ok(markdown.includes(`.cursor/skills/${skill}/`), skill);
    assert.ok(markdown.includes(`struct:${skill}`), skill);
  }
  assert.doesNotMatch(markdown, /\bstruct-query\b/);
  assert.doesNotMatch(markdown, /0\.7\.0|deprecated pointer/i);
  assert.ok(markdown.includes('references/'));
  assert.ok(markdown.includes('https://docs.struct.ai/quickstart#reuse-the-observability-skill'));
  assert.doesNotMatch(markdown, /append the notice to `SKILL\.md`/);
  assert.ok(markdown.includes('> Use struct-debug to check whether the checkout latency monitor exists'));
  assert.ok(markdown.includes('confirm `struct-observability` instead'));
  assert.ok(
    markdown.includes(
      '> Use struct-observability to check whether the checkout latency monitor exists. Report its name and state. Make no changes.'
    )
  );
  assert.ok(markdown.includes('struct docs mcp'));
  assert.ok(markdown.includes('list_monitors'));
  assert.doesNotMatch(markdown, /<SetupPrompt|<Visibility/);

  const alias = runOffline(['docs', 'mcp/plugin']);
  assert.equal(alias.status, 0, alias.stderr);
  assert.ok(alias.stdout.includes(markdown));
});

test('bundled SDK docs preserve code-fence imports and integration docs expand MDX snippets', () => {
  const py = JSON.parse(runOffline(['docs', 'instrumentation/python', '--json']).stdout);
  assert.match(py.markdown, /import os/);
  assert.match(py.markdown, /from struct_sdk import struct/);

  const ts = JSON.parse(runOffline(['docs', 'instrumentation/typescript', '--json']).stdout);
  assert.match(ts.markdown, /import \{ struct \} from '@struct-ai\/sdk'/);

  for (const integration of ['github', 'slack']) {
    const doc = JSON.parse(runOffline(['docs', integration, '--json']).stdout);
    assert.doesNotMatch(doc.markdown, /<VerifyAppConnection\s*\/>/);
    assert.doesNotMatch(doc.markdown, /<Permissions\s*\/>/);
    assert.doesNotMatch(doc.markdown, /\{\/\*/);
    assert.match(doc.markdown, /struct connections test/);
    assert.match(doc.markdown, /Permissions/i);
  }
  // Section anchors are preserved beside the offline CLI topic command.
  assert.match(
    py.markdown,
    /https:\/\/docs\.struct\.ai\/observability\/instrumentation#create-an-ingest-key/
  );
});

test('struct docs search finds matching guides and ranks results', () => {
  const searchRun = runOffline(['docs', 'search', 'heartbeat', '--json']);
  assert.equal(searchRun.status, 0, searchRun.stderr);
  const res = JSON.parse(searchRun.stdout);
  assert.equal(res.query, 'heartbeat');
  assert.ok(res.matches.length >= 1);
  assert.ok(res.matches.some((m) => m.topic === 'monitors/create' || m.topic === 'quickstart'));

  const textRun = runOffline(['docs', 'search', 'observations']);
  assert.equal(textRun.status, 0, textRun.stderr);
  assert.match(textRun.stdout, /observations — Observations/);
});

test('struct observations guide works offline, rejects prototype keys, and never echoes secret operands', () => {
  const full = runOffline(['observations', 'guide', '--json']);
  assert.equal(full.status, 0, full.stderr);
  const parsed = JSON.parse(full.stdout);
  assert.match(parsed.version, /^observation-guide-[0-9a-f]{10}$/);
  assert.match(parsed.guide, /SIL/);
  assert.doesNotMatch(parsed.guide, /You can only add/);
  assert.ok(parsed.examples.event_on_return);
  assert.ok(parsed.examples.span_with_duration);

  const example = runOffline(['observations', 'guide', 'span_with_duration', '--json']);
  assert.equal(example.status, 0, example.stderr);
  const ex = JSON.parse(example.stdout);
  assert.equal(ex.topic, 'span_with_duration');
  assert.match(ex.text, /duration_s/);

  for (const invalid of ['constructor', '__proto__', 'toString', 'sk-secret-token-42']) {
    const bad = runOffline(['observations', 'guide', invalid, '--json']);
    assert.equal(bad.status, 1, invalid);
    const parsedErr = JSON.parse(bad.stdout);
    assert.equal(parsedErr.error.code, 'unknown_topic');
    assert.doesNotMatch(bad.stdout + bad.stderr, /sk-secret-token-42/);
  }
});

test('offline guidance distinguishes capture volume from monitor replay', () => {
  const { workflow } = JSON.parse(runOffline(['observations', 'guide', '--json']).stdout);
  assert.match(workflow, /Reuse existing signals/);
  assert.match(workflow, /only on request or when uncertain about a hot path/);
  assert.match(workflow, /struct monitors preview/);
  const sil = JSON.parse(runOffline(['docs', 'sil', '--json']).stdout);
  assert.match(sil.markdown, /one recent matching row/);
  const guide = runOffline(['docs', 'monitors/create', '--json']);
  assert.equal(guide.status, 0, guide.stderr);
  const { markdown } = JSON.parse(guide.stdout);
  assert.match(markdown, /counts potential emissions/);
  assert.match(markdown, /replays an alert condition/);
  assert.match(markdown, /struct observations verify/);
  assert.doesNotMatch(markdown, /observability and workspace activation must/);
  for (const group of ['observations', 'monitors']) {
    const help = runOffline([group, '--help']);
    assert.equal(help.status, 0, help.stderr);
    assert.match(help.stdout, /struct monitors preview/);
    if (group === 'observations') {
      assert.match(help.stdout, /Optional volume estimate/);
      assert.ok(
        help.stdout.indexOf('observations publish') < help.stdout.indexOf('observations preview')
      );
    }
  }
});

test('bundled guides use current commands and public examples', async () => {
  for (const kind of ['bundled', 'core']) {
    const {
      default: { docs, observationGuide },
    } = await import('../dist/generated/' + kind + '-docs.js');
    for (const doc of docs) {
      assert.doesNotMatch(
        doc.markdown,
        /(?:^|`)struct (?:automonitors|triage|build-agent|artifacts|skills|memory|automations|settings observability|deploys send)\b/m,
        doc.topic
      );
      assert.doesNotMatch(
        doc.markdown,
        /upcoming CLI|<Visibility |<SetupPrompt|struct-agent-content/i,
        doc.topic
      );
      assert.doesNotMatch(doc.markdown, /paired_events|CLI \*\*7\.0\.0\*\* is not yet published/);
      for (const [, example] of doc.markdown.matchAll(/`struct observations guide (\w+)`/g)) {
        assert.ok(Object.hasOwn(observationGuide.examples, example), doc.topic + ': ' + example);
      }
      assert.match(doc.sourceUrl, /^https:\/\/docs\.struct\.ai\//);
      if (kind === 'core')
        assert.doesNotMatch(doc.markdown, /`struct (?:agent|init|whoami|connect|orgs)\b/);
    }
    assert.equal(Object.keys(observationGuide.examples).length, 6);
    for (const { text } of Object.values(observationGuide.examples)) {
      const json = /```json\n([\s\S]+?)\n```/.exec(text);
      assert.equal(JSON.parse(json[1]).version, '0.1.0');
    }
  }
});

test('the CLI guide names its own version, and no guide sends readers to itself', async () => {
  const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
  for (const kind of ['bundled', 'core']) {
    const { default: { docs } } = await import('../dist/generated/' + kind + '-docs.js');
    for (const { topic, markdown } of docs) {
      assert.ok(!markdown.includes(` docs ${topic}\`)`), topic);
      if (topic !== 'cli') continue;
      const intro = `These guides describe Struct CLI ${version}. Use \`struct agent --help\` for Agent commands.\n\n## `;
      assert.ok(markdown.includes(intro));
    }
  }
});

test('the CLI guide names its own version whichever version the public docs are written for', (t) => {
  const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
  const root = mkdtempSync(join(tmpdir(), 'struct-guides-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const script = join(root, 'cli/scripts/bundle-docs.mjs');
  const docsRoot = join(root, 'public-docs');
  cpSync(new URL('../scripts/bundle-docs.mjs', import.meta.url), script);
  cpSync(new URL('../../docs', import.meta.url), docsRoot, { recursive: true });
  const page = join(docsRoot, 'reference/cli.mdx');
  const source = readFileSync(page, 'utf8');
  for (const introduction of [
    'These guides are written for CLI **6.1.0**.\n\nCLI **7.0.0** is not yet published.',
    'These guides are written for CLI **7**.',
  ]) {
    writeFileSync(page, source.replace(/^These guides are written for CLI .*$/m, introduction));
    const build = spawnSync(process.execPath, [script], {
      env: { ...process.env, STRUCT_CLI_DOCS: docsRoot },
      encoding: 'utf8',
    });
    assert.equal(build.status, 0, build.stderr);
    const bundle = readFileSync(join(root, 'cli/src/generated/bundled-docs.ts'), 'utf8');
    const { docs } = JSON.parse(bundle.slice(bundle.indexOf('{'), bundle.lastIndexOf('}') + 1));
    const { markdown } = docs.find(({ topic }) => topic === 'cli');
    assert.match(markdown, new RegExp(`^These guides describe Struct CLI ${version}\\.`, 'm'));
    assert.ok(markdown.includes(`npm install -g @struct-ai/cli@${version}`));
    assert.doesNotMatch(bundle, /not yet published|These guides are written for/);
  }
});

test('self-hosting links resolve outside the source tree and keep offline topic shortcuts', async () => {
  const { default: { docs } } = await import('../dist/generated/core-docs.js');
  const guide = docs.find(({ topic }) => topic === 'quick-start').markdown;
  assert.ok(guide.includes('https://docs.struct.ai/self-hosting/overview#what-you-need'));
  assert.ok(guide.includes('https://docs.struct.ai/self-hosting/first-alert) (`struct --mode self-hosted docs first-alert`)'));
  assert.ok(guide.includes('https://github.com/struct-dot-ai/struct/blob/main/image/README.md#building'));
  for (const doc of docs) {
    assert.doesNotMatch(doc.markdown, /\]\((?!https?:|#)[\w./-]+\.mdx?[#)]/, doc.topic);
  }
});
