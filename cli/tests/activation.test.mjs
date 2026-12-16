/** Workspace activation messaging after login and whoami, and for gated API calls. */
import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import os from 'node:os';
import { afterEach, beforeEach, mock, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { API_CONFIG } = await import('../dist/constants.js');
const { ProfileStore, currentOrigin } = await import('../dist/config/profiles.js');
const { getCurrentTenant } = await import('../dist/api/struct-api.js');
const { SETUP_CALL_URL, activationFromMe, activationMessage } =
  await import('../dist/api/activation.js');
const { CliError, ExitCode } = await import('../dist/cli/runtime.js');

const BOOKING = 'https://cal.example/struct-setup';
let struct;
let home;

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { 'token-fixture': 't-acme' };
  home = await tempHome();
});

afterEach(async () => {
  mock.restoreAll();
  await struct.close();
  await removeHome(home);
});

const notBooked = (url) =>
  "Your workspace isn't activated yet. Book a short setup call to activate it:\n" +
  `  ${url}\nQuestions? Email team@struct.ai`;
const booked =
  "Your workspace isn't activated yet. We'll email you after your setup call.\n" +
  'Questions? Email team@struct.ai';

function login(args = []) {
  return runCli(['login', '--with-token', ...args], {
    home,
    server: struct.origin(),
    stdin: 'token-fixture',
  });
}

test('login on an unactivated workspace prints the booking link and still succeeds', async () => {
  struct.state.activation = { activated: false, setupCallBooked: false, bookingUrl: BOOKING };
  const { code, stdout, stderr } = await login();
  assert.equal(code, 0);
  assert.ok(stderr.includes(notBooked(BOOKING)));
  assert.equal(stdout, '');
});

test('login says a booked setup call is pending', async () => {
  struct.state.activation = { activated: false, setupCallBooked: true, bookingUrl: BOOKING };
  const { stderr } = await login();
  assert.ok(stderr.includes(booked));
  assert.ok(!stderr.includes(BOOKING));
});

test('login --json reports activation fields instead of the message', async () => {
  struct.state.activation = { activated: false, setupCallBooked: false, bookingUrl: BOOKING };
  const { stdout, stderr } = await login(['--json']);
  const output = JSON.parse(stdout);
  assert.equal(output.loggedIn, true);
  assert.equal(output.reauthenticated, false);
  assert.equal(output.activated, false);
  assert.equal(output.setupCallBooked, false);
  assert.equal(output.bookingUrl, BOOKING);
  assert.ok(!stderr.includes("isn't activated"));
});

test('unknown activation never fails login or whoami and skips the note', async () => {
  struct.state.activation = { activated: null, setupCallBooked: null, bookingUrl: BOOKING };
  const output = JSON.parse((await login(['--json'])).stdout);
  assert.equal('activated' in output, false);
  const whoami = await runCli(['whoami'], { home, server: struct.origin() });
  assert.equal(whoami.code, 0);
  assert.ok(!whoami.stderr.includes("isn't activated"));
});

test('an unknown booking status stays unknown: activation is kept, booking advice is left out', async () => {
  struct.state.activation = { activated: false, setupCallBooked: null, bookingUrl: BOOKING };
  assert.deepEqual(activationFromMe(struct.state.activation), {
    activated: false,
    setupCallBooked: null,
  });
  const output = JSON.parse((await login(['--json'])).stdout);
  assert.equal(output.activated, false);
  assert.equal(output.setupCallBooked, null);
  assert.equal('bookingUrl' in output, false);
  const whoami = await runCli(['whoami'], { home, server: struct.origin() });
  assert.equal(whoami.code, 0);
  assert.ok(
    whoami.stderr.includes("Your workspace isn't activated yet.\nQuestions? Email team@struct.ai")
  );
  assert.ok(!whoami.stderr.includes(BOOKING));
  assert.ok(!/book/i.test(whoami.stderr), whoami.stderr);
});

test('an activation answer without bookingUrl is unknown: no note, no fields', async () => {
  struct.state.activation = { activated: false, setupCallBooked: false };
  const { code, stdout, stderr } = await login(['--json']);
  assert.equal(code, 0, stderr);
  const output = JSON.parse(stdout);
  assert.equal(output.loggedIn, true);
  assert.equal('activated' in output, false);
  assert.ok(!stderr.includes("isn't activated"));
  const whoami = await runCli(['whoami'], { home, server: struct.origin() });
  assert.equal(whoami.code, 0);
  assert.ok(!whoami.stderr.includes("isn't activated"));
  assert.equal(
    activationFromMe({ activated: false, setupCallBooked: false, bookingUrl: null }),
    null
  );
});

test('whoami shows the activation note, with the default booking page for a non-link bookingUrl', async () => {
  struct.state.activation = { activated: false, setupCallBooked: false, bookingUrl: '' };
  const { code, stderr } = await runCli(['whoami'], {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: 'token-fixture' },
  });
  assert.equal(code, 0);
  assert.ok(stderr.includes(notBooked(SETUP_CALL_URL)));
});

test('only http(s) booking links are shown', () => {
  const activation = activationFromMe({
    activated: false,
    setupCallBooked: false,
    bookingUrl: 'javascript:alert(1)',
  });
  assert.equal(activation.bookingUrl, SETUP_CALL_URL);
  assert.equal(activationMessage({ activated: true, setupCallBooked: false }), null);
  assert.equal(SETUP_CALL_URL, 'https://cal.com/deepanm/struct-onboarding');
});

test('account_not_activated (403) becomes a non-auth CLI error; other 403s pass through', async () => {
  mock.method(os, 'homedir', () => home);
  let tenantResponse;
  const server = http.createServer((_req, res) => {
    res.statusCode = tenantResponse.status;
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify(tenantResponse.body));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  try {
    API_CONFIG.BASE_URL = `http://127.0.0.1:${server.address().port}`;
    const store = new ProfileStore();
    await store.save({
      version: 2,
      serverOrigin: currentOrigin(),
      workspace: { id: 't1' },
      source: 'oauth',
      accessToken: 'api-fixture',
      expiresAt: Date.now() + 3600000,
      savedAt: Date.now(),
    });
    tenantResponse = {
      status: 403,
      body: { code: 'account_not_activated', message: 'Not activated', bookingUrl: BOOKING },
    };
    await assert.rejects(getCurrentTenant(), (error) => {
      assert.ok(error instanceof CliError);
      assert.equal(error.code, 'account_not_activated');
      assert.equal(error.exitCode, ExitCode.Error);
      assert.equal(error.message, notBooked(BOOKING));
      assert.deepEqual(error.details, { bookingUrl: BOOKING });
      return true;
    });
    tenantResponse = { status: 403, body: { code: 'account_not_activated' } };
    await assert.rejects(
      getCurrentTenant(),
      (e) => e.message === notBooked(SETUP_CALL_URL) && !('bookingUrl' in e.details)
    );
    tenantResponse = { status: 403, body: { detail: 'Forbidden' } };
    await assert.rejects(getCurrentTenant(), (error) => {
      assert.ok(!(error instanceof CliError));
      assert.equal(error.response?.status, 403);
      return true;
    });
  } finally {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});
