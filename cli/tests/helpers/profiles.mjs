import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { join } from 'node:path';
import { cli, removeHome, startStruct, tempHome } from './fixture.mjs';

// The pack check runs these same tests through the installed npm executable.
export async function profileFixture(t) {
  const home = await tempHome();
  const api = await startStruct();
  const obs = await startStruct();
  t.after(async () => {
    await Promise.all([api.close(), obs.close(), removeHome(home)]);
  });
  api.state.envTokens = { 'fixture-cloud': 't-acme', 'fixture-other': 't-demo' };
  for (const server of [api, obs]) {
    server.state.api = ({ path }) => {
      if (path === '/api/monitors/templates') return { body: { templates: [] } };
      if (path === '/api/monitors/') return { body: { monitors: [] } };
    };
  }
  const run = async (args, { env = {}, input = '', code = 0 } = {}) => {
    const bin = process.env.STRUCT_TEST_BIN;
    const child = spawn(bin || process.execPath, [...(bin ? [] : [cli]), ...args, '--json'], {
      cwd: home,
      env: {
        PATH: process.env.PATH,
        HOME: home,
        STRUCT_PROMPT_DISABLED: '1',
        NODE_OPTIONS: process.env.NODE_OPTIONS,
        NO_PROXY: '127.0.0.1',
        ...env,
      },
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (data) => (stdout += data));
    child.stderr.on('data', (data) => (stderr += data));
    child.stdin.end(input);
    const [status] = await once(child, 'close');
    assert.equal(status, code, args.join(' ') + ' ' + stderr + stdout.slice(0, 200));
    assert.doesNotMatch(stdout + stderr, /fixture-(cloud|core|other|wrong)/);
    return JSON.parse(stdout);
  };
  return { run, api, obs, root: join(home, '.struct', 'servers') };
}
