/**
 * In-process checks that need a terminal or the request options: the hidden prompt every command
 * asks for a secret with, `secrets set --stdin` refuses a terminal (it would echo the secret), and
 * deploy webhook changes wait the server's provisioning budget plus a margin instead of the
 * default request timeout.
 */
import assert from 'node:assert/strict';
import { PassThrough } from 'node:stream';
import { afterEach, test } from 'node:test';

const { TIMEOUTS } = await import('../dist/constants.js');
const { webhookChangeOptions } = await import('../dist/commands/github-webhook.js');
const { buildAgentSecretsSetCommand } = await import('../dist/commands/build-agent-secrets.js');
const { promptSecret } = await import('../dist/cli/secrets.js');

const stdinTTY = process.stdin.isTTY;

afterEach(() => {
  process.stdin.isTTY = stdinTTY;
  delete process.env.STRUCT_TOKEN;
});

test('deploy webhook changes wait the server provisioning budget plus a margin', () => {
  const options = webhookChangeOptions({ timeout: TIMEOUTS.DEFAULT_REQUEST_MS, maxRedirects: 0 });
  assert.equal(options.timeout, TIMEOUTS.WEBHOOK_CHANGE_MS);
  assert.equal(options.maxRedirects, 0);
  assert.equal(options.timeout, 180000);
  assert.ok(TIMEOUTS.WEBHOOK_CHANGE_MS > TIMEOUTS.DEFAULT_REQUEST_MS);
});

test(
  'the hidden prompt asks on stderr and never shows what is typed',
  { timeout: 10_000 },
  async () => {
    const typed = 'sb_secret_typed_0123456789DONOTPRINT';
    // `struct connect` and `struct scrape-endpoints` echo nothing; `struct agent jobs build` echoes `*`.
    for (const mask of [undefined, '*']) {
      const input = new PassThrough();
      const seen = { stderr: '', stdout: '' };
      const write = { stderr: process.stderr.write, stdout: process.stdout.write };
      let asked;
      const askedOnStderr = new Promise((resolve) => {
        asked = resolve;
      });
      process.stderr.write = (chunk) => {
        seen.stderr += String(chunk);
        if (seen.stderr.includes('the password:')) asked();
        return true;
      };
      process.stdout.write = (chunk, ...rest) => {
        seen.stdout += String(chunk);
        return write.stdout.call(process.stdout, chunk, ...rest);
      };
      let value;
      try {
        // The default output: only the keys typed are given.
        const answer = promptSecret('the password', { mask, input });
        await askedOnStderr;
        input.write(`${typed}\r`);
        value = await answer;
      } finally {
        process.stderr.write = write.stderr;
        process.stdout.write = write.stdout;
      }
      assert.equal(value, typed);
      assert.ok(!seen.stderr.includes(typed), 'what is typed is never shown');
      assert.equal(seen.stderr.includes('*'), mask === '*');
      assert.ok(!seen.stdout.includes('the password'), 'stdout keeps only command data');
    }
  }
);

test('secrets set --stdin refuses a terminal before reading anything', async () => {
  process.env.STRUCT_TOKEN = 'at-unused'; // no request is made
  process.stdin.isTTY = true;
  await assert.rejects(buildAgentSecretsSetCommand('TOKEN', { stdin: true }, {}), (error) => {
    assert.equal(error.code, 'value_required');
    assert.match(error.message, /omit --stdin for the hidden prompt/);
    return true;
  });
});
