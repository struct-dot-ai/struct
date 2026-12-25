import assert from 'node:assert/strict';
import http from 'node:http';
import { EventEmitter } from 'node:events';
import { mock, test } from 'node:test';
import { startLoopbackLogin } from '../dist/auth/oauth-flow.js';
import { API_CONFIG } from '../dist/constants.js';

API_CONFIG.BASE_URL = 'http://127.0.0.1:1';

test('callback binds an ephemeral IPv4 loopback port and escapes attacker-controlled error HTML', async () => {
  let handler;
  let bind;
  const server = new EventEmitter();
  server.close = () => {};
  server.address = () => ({ port: 54321 });
  server.listen = (...args) => {
    bind = args;
    args.at(-1)();
  };
  mock.method(http, 'createServer', (callback) => {
    handler = callback;
    return server;
  });
  try {
    const login = await startLoopbackLogin(60000);
    assert.equal(bind[0], 0);
    assert.equal(bind[1], '127.0.0.1');
    const authorize = new URL(login.url);
    assert.equal(authorize.searchParams.get('redirect_uri'), 'http://127.0.0.1:54321/callback');
    // API login uses the server's default audience: no resource parameter.
    assert.equal(authorize.searchParams.has('resource'), false);
    let body;
    handler(
      { url: '/callback?error=' + encodeURIComponent('<script>"x" & \'y\'</script>') },
      {
        writeHead(status) {
          assert.equal(status, 400);
        },
        end(value) {
          body = value;
        },
      }
    );
    await assert.rejects(login.tokens, /OAuth error/);
    assert.ok(body.includes('&lt;script&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/script&gt;'));
    assert.ok(!body.includes('<script>'));
  } finally {
    mock.restoreAll();
  }
});

test('callback rejects a mismatched state and ignores other paths', async () => {
  let handler;
  const server = new EventEmitter();
  server.close = () => {};
  server.address = () => ({ port: 1 });
  server.listen = (...args) => args.at(-1)();
  mock.method(http, 'createServer', (callback) => {
    handler = callback;
    return server;
  });
  try {
    const login = await startLoopbackLogin(60000);
    const statuses = [];
    const res = { writeHead: (status) => statuses.push(status), end() {} };
    handler({ url: '/favicon.ico' }, res);
    handler({ url: '/callback?code=abc&state=forged' }, res);
    assert.deepEqual(statuses, [404, 400]);
    await assert.rejects(login.tokens, /Invalid state/);
  } finally {
    mock.restoreAll();
  }
});

test('a request URL that cannot be parsed gets 400 and the login keeps waiting', async () => {
  let handler;
  const server = new EventEmitter();
  server.close = () => {};
  server.address = () => ({ port: 1 });
  server.listen = (...args) => args.at(-1)();
  mock.method(http, 'createServer', (callback) => {
    handler = callback;
    return server;
  });
  try {
    const login = await startLoopbackLogin(60000);
    const statuses = [];
    const res = { writeHead: (status) => statuses.push(status), end() {} };
    assert.doesNotThrow(() => handler({ url: '//' }, res));
    assert.deepEqual(statuses, [400]);
    const pending = Symbol('pending');
    const outcome = await Promise.race([
      login.tokens.then(
        () => 'resolved',
        () => 'rejected'
      ),
      new Promise((resolve) => setTimeout(() => resolve(pending), 50)),
    ]);
    assert.equal(outcome, pending);
    login.close();
    await assert.rejects(login.tokens, /stopped/);
  } finally {
    mock.restoreAll();
  }
});

/** A response that records what the callback sent. */
function fakeResponse() {
  const res = new EventEmitter();
  res.writableEnded = false;
  res.destroyed = false;
  res.writeHead = (status) => (res.status = status);
  res.end = (body, done) => {
    res.body = body;
    res.writableEnded = true;
    done?.();
  };
  return res;
}

test('the browser that brings the code waits for the outcome, and a late callback is refused', async () => {
  let handler;
  const server = new EventEmitter();
  server.close = () => {};
  server.address = () => ({ port: 1 });
  server.listen = (...args) => args.at(-1)();
  mock.method(http, 'createServer', (callback) => {
    handler = callback;
    return server;
  });
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const login = await startLoopbackLogin(60000);
    const state = new URL(login.url).searchParams.get('state');
    const res = fakeResponse();
    handler({ url: `/callback?code=abc&state=${state}` }, res);
    assert.equal(res.writableEnded, false, 'no page before the login has an outcome');
    const late = fakeResponse();
    handler({ url: `/callback?code=def&state=${state}` }, late);
    assert.equal(late.status, 404);

    await login.answer({ ok: false, message: 'You approved <Acme>.' });
    assert.equal(res.status, 400);
    assert.match(res.body, /Sign-in failed/);
    assert.match(res.body, /You approved &lt;Acme&gt;\. You can close this tab\./);
    await login.answer({ ok: true });
    assert.equal(res.status, 400, 'only the first answer is shown');
  } finally {
    mock.timers.reset();
    mock.restoreAll();
  }
});

test('without an answer the waiting browser is sent back to the terminal', async () => {
  let handler;
  const server = new EventEmitter();
  server.close = () => {};
  server.address = () => ({ port: 1 });
  server.listen = (...args) => args.at(-1)();
  mock.method(http, 'createServer', (callback) => {
    handler = callback;
    return server;
  });
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const login = await startLoopbackLogin(60000);
    const state = new URL(login.url).searchParams.get('state');
    const res = fakeResponse();
    handler({ url: `/callback?code=abc&state=${state}` }, res);
    mock.timers.tick(59999);
    assert.equal(res.writableEnded, false);
    mock.timers.tick(1);
    assert.equal(res.status, 200);
    assert.match(res.body, /Return to your terminal to finish signing in/);
    assert.doesNotMatch(res.body, /signed in to the Struct CLI/);
  } finally {
    mock.timers.reset();
    mock.restoreAll();
  }
});
