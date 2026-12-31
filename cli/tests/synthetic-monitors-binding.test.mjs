/**
 * `struct synthetic-monitors remove` binds the login before its confirmation prompt: a workspace
 * switch in another terminal while the prompt waits never removes from the other workspace, and
 * declining removes nothing. Runs the built command in-process with a stand-in terminal prompt.
 */
import assert from 'node:assert/strict';
import os from 'node:os';
import { afterEach, beforeEach, mock, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { useEdition } = await import('../dist/observability/edition.js');
const { CLOUD_EDITION } = await import('../dist/cloud/edition.js');
useEdition(CLOUD_EDITION);
const { API_CONFIG } = await import('../dist/constants.js');
const { syntheticRemoveCommand } = await import('../dist/commands/synthetic-monitors.js');
const { default: inquirer } = await import('inquirer');

let struct;
let home;
let removed;
const tty = { stdin: process.stdin.isTTY, stdout: process.stdout.isTTY };
const createPromptModule = inquirer.createPromptModule;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  mock.method(os, 'homedir', () => home);
  API_CONFIG.BASE_URL = struct.origin();
  const opts = { home, server: struct.origin() };
  for (const workspace of ['t-demo', 't-acme']) {
    struct.state.approve = workspace;
    const name = struct.state.workspaces[workspace].name;
    const login = await loginApproving(['--no-browser', '--org', name], opts);
    assert.equal(login.code, 0, login.stderr);
  }
  removed = [];
  struct.state.api = async ({ method, path, grant }) => {
    if (method === 'DELETE' && path === '/api/synthetic-monitors/sm-1') {
      removed.push(grant?.workspace);
      return { status: 204 };
    }
    return undefined;
  };
  // A terminal, and a person who is asked.
  process.stdin.isTTY = true;
  process.stdout.isTTY = true;
  delete process.env.STRUCT_PROMPT_DISABLED;
  mock.method(console, 'log', () => {});
  mock.method(console, 'error', () => {});
});

afterEach(async () => {
  mock.restoreAll();
  inquirer.createPromptModule = createPromptModule;
  process.stdin.isTTY = tty.stdin;
  process.stdout.isTTY = tty.stdout;
  await struct.close();
  await removeHome(home);
});

test('remove reaches the workspace selected when the person was asked', async () => {
  let asked = 0;
  inquirer.createPromptModule = () => async () => {
    asked += 1;
    // In another terminal, before answering: a switch to the other workspace.
    const switched = await runCli(['orgs', 'switch', 'DemoCo', '--json'], {
      home,
      server: struct.origin(),
    });
    assert.equal(switched.code, 0, switched.stderr);
    return { answer: true };
  };

  await syntheticRemoveCommand('sm-1', {});

  assert.equal(asked, 1);
  assert.deepEqual(removed, ['t-acme']);
});

test('declining removes nothing', async () => {
  let asked = 0;
  inquirer.createPromptModule = () => async () => {
    asked += 1;
    return { answer: false };
  };

  await assert.rejects(
    () => syntheticRemoveCommand('sm-1', {}),
    (error) => error.code === 'cancelled' && error.exitCode === 2
  );

  assert.equal(asked, 1);
  assert.deepEqual(removed, []);
});
