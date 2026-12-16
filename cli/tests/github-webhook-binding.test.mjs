/**
 * `struct github deploy-webhook rotate` binds the login before its confirmation prompt: a
 * workspace switch in another terminal while the prompt waits never rotates the other
 * workspace's webhook. Runs the built command in-process with a stand-in terminal prompt.
 */
import assert from 'node:assert/strict';
import os from 'node:os';
import { afterEach, beforeEach, mock, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { API_CONFIG } = await import('../dist/constants.js');
const { githubWebhookRotateCommand } = await import('../dist/commands/github-webhook.js');
const { default: inquirer } = await import('inquirer');

let struct;
let home;
const tty = { stdin: process.stdin.isTTY, stdout: process.stdout.isTTY };
const createPromptModule = inquirer.createPromptModule;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  mock.method(os, 'homedir', () => home);
  API_CONFIG.BASE_URL = struct.origin();
});

afterEach(async () => {
  mock.restoreAll();
  inquirer.createPromptModule = createPromptModule;
  process.stdin.isTTY = tty.stdin;
  process.stdout.isTTY = tty.stdout;
  await struct.close();
  await removeHome(home);
});

test('rotate reaches the workspace selected when the person was asked', async () => {
  const opts = { home, server: struct.origin() };
  for (const workspace of ['t-demo', 't-acme']) {
    struct.state.approve = workspace;
    const name = struct.state.workspaces[workspace].name;
    const login = await loginApproving(['--no-browser', '--admin', '--org', name], opts);
    assert.equal(login.code, 0, login.stderr);
  }
  const rotated = [];
  struct.state.api = async ({ method, path, grant }) => {
    if (method === 'POST' && path === '/api/settings/github/deployment-webhook/rotate') {
      rotated.push(grant?.workspace);
      return {
        body: {
          payloadUrl: 'https://struct.test/webhook/x',
          secret: 'whsec-rotated',
          credentialsRevealed: true,
          events: ['workflow_run'],
          contentType: 'application/json',
          provisionStatus: 'updated',
        },
      };
    }
    return undefined;
  };
  // A terminal, and a person who switches workspace in another terminal before answering.
  process.stdin.isTTY = true;
  process.stdout.isTTY = true;
  delete process.env.STRUCT_PROMPT_DISABLED;
  let asked = 0;
  inquirer.createPromptModule = () => async () => {
    asked += 1;
    const switched = await runCli(['orgs', 'switch', 'DemoCo', '--json'], opts);
    assert.equal(switched.code, 0, switched.stderr);
    return { answer: true };
  };
  mock.method(console, 'log', () => {});
  mock.method(console, 'error', () => {});

  await githubWebhookRotateCommand({});

  assert.equal(asked, 1);
  assert.deepEqual(rotated, ['t-acme']);
});
