/**
 * The Observations runtime's transport: one HTTP request, the configuration client's identity,
 * and delivery's admission, flush and status.
 */
import { spawn } from 'node:child_process';
import { pbkdf2, randomBytes } from 'node:crypto';
import * as http from 'node:http';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { gunzipSync } from 'node:zlib';

import { context, ROOT_CONTEXT, type ContextManager } from '@opentelemetry/api';
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks';
import { afterEach, describe, expect, it } from 'vitest';

import { ConfigClient, parseDescriptor } from '../../src/observations/runtime/config-client.js';
import { Delivery, deliveryHeader, MAX_QUEUED_BATCHES } from '../../src/observations/runtime/delivery.js';
import { HttpFailure, nodeHttp, type HttpRequest, type HttpResponse } from '../../src/observations/runtime/http.js';

const here = dirname(fileURLToPath(import.meta.url));
// tsx's transform cache is shared by every process on the machine; under a parallel test run a
// child sometimes read another process's half-written entry and imported a module without its
// exports (`Delivery is not a constructor`). Child processes compile without it.
const childEnv = { ...process.env, TSX_DISABLE_CACHE: '1' };
// Under heavy parallel load tsx has loaded these TypeScript modules as CommonJS, whose namespace
// holds the exports under `default` (and `module.exports`). Child scripts import through this,
// so they get the same exports from either form.
const CHILD_LOAD = `const load = async (url) => {
  const namespace = await import(url);
  const own = Object.keys(namespace).filter((key) => key !== 'default' && key !== 'module.exports');
  return own.length === 0 && namespace.default && typeof namespace.default === 'object' ? namespace.default : namespace;
};`;
const servers: http.Server[] = [];

afterEach(async () => {
  for (const server of servers.splice(0)) {
    server.closeAllConnections?.();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});

async function listen(handler: http.RequestListener): Promise<string> {
  const server = http.createServer(handler);
  servers.push(server);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  return `http://127.0.0.1:${(server.address() as { port: number }).port}`;
}

const ok = (status = 202): HttpResponse => ({ status, headers: {}, body: Buffer.alloc(0), overflow: false });

describe('one HTTP request', () => {
  it('rejects a request Node refuses to build, and leaves no timer that throws later', async () => {
    const uncaught: unknown[] = [];
    const onUncaught = (error: unknown): void => {
      uncaught.push(error);
    };
    process.on('uncaughtException', onUncaught);
    try {
      const url = await listenOnce();
      await expect(
        nodeHttp({ method: 'GET', url, headers: { authorization: 'Bearer a\nb' }, timeoutMs: 30, maxBytes: 10 })
      ).rejects.toEqual(new HttpFailure('invalid_request'));
      await new Promise((resolve) => setTimeout(resolve, 80));
    } finally {
      process.off('uncaughtException', onUncaught);
    }
    expect(uncaught).toEqual([]);
  });
});

async function listenOnce(): Promise<string> {
  return listen((_req, res) => res.end('ok'));
}

describe('the configuration client', () => {
  it('sends a new identity, without the held validator or base artifact, after setIdentity', async () => {
    const requests: HttpRequest[] = [];
    const descriptor = Buffer.from(
      JSON.stringify({
        format: 'struct-config/1',
        scope: { tenantId: 't', service: 's', environment: 'e', incarnation: 'i' },
        kind: 'full',
        result: { revision: 1, artifactId: 'art_1' },
        head: { revision: 1 },
        compressedBytes: 3,
        decodedBytes: 0,
        payloadSha256: '0'.repeat(64),
        serverNow: new Date().toISOString(),
      })
    );
    const client = new ConfigClient({
      apiUrl: 'http://api.test',
      apiKey: 'sk',
      service: 's',
      environment: 'e',
      identity: { 'X-Struct-Native': 'struct-observation-js/1; module=1', 'X-Struct-Capabilities': 'native:node-js' },
      send: async (request) => {
        requests.push(request);
        if (request.url.includes('/artifacts/')) return { ...ok(200), body: Buffer.from('abc') };
        if (request.headers['if-none-match']) return ok(304);
        return { status: 200, headers: { etag: 'W/"one"' }, body: descriptor, overflow: false };
      },
      onPackage: () => null,
      onDisabled: () => undefined,
      onSuccess: () => undefined,
      onFailure: () => undefined,
    });
    await client.pollNow();
    await client.pollNow();
    const conditional = requests.filter((r) => r.url.includes('/config'))[1];
    expect(conditional.headers['if-none-match']).toBe('W/"one"');
    expect(conditional.headers['X-Struct-Base-Artifact']).toBe('art_1');
    client.setIdentity({ 'X-Struct-Capabilities': 'config:struct-config/1' });
    await client.pollNow();
    const after = requests.filter((r) => r.url.includes('/config')).at(-1)!;
    expect(after.headers['X-Struct-Native']).toBeUndefined();
    expect(after.headers['X-Struct-Capabilities']).toBe('config:struct-config/1');
    expect(after.headers['if-none-match']).toBeUndefined();
    expect(after.headers['X-Struct-Base-Artifact']).toBeUndefined();
    client.stop();
  });

  it('accepts scopeId-only, tenantId-only, and matching dual-emission full and disabled descriptors', () => {
    const baseFull = (scope: Record<string, unknown>) =>
      Buffer.from(
        JSON.stringify({
          format: 'struct-config/1',
          scope: { ...scope, service: 's', environment: 'e', incarnation: 'i' },
          kind: 'full',
          result: { revision: 1, artifactId: 'art_1' },
          head: { revision: 1 },
          compressedBytes: 3,
          decodedBytes: 0,
          payloadSha256: '0'.repeat(64),
          serverNow: new Date().toISOString(),
        })
      );
    const baseDisabled = (scope: Record<string, unknown>, code = 'observations_turned_off') =>
      Buffer.from(
        JSON.stringify({
          format: 'struct-config/1',
          scope: { ...scope, service: 's', environment: 'e' },
          kind: 'disabled',
          reason: { code, message: 'turned off' },
          serverNow: new Date().toISOString(),
        })
      );

    const scopeOnly = parseDescriptor(baseFull({ scopeId: 'open_1' }), 's', 'e');
    const tenantOnly = parseDescriptor(baseFull({ tenantId: 'open_1' }), 's', 'e');
    const dual = parseDescriptor(baseFull({ scopeId: 'open_1', tenantId: 'open_1' }), 's', 'e');
    expect(scopeOnly).toMatchObject({ kind: 'full', scopeId: 'open_1', artifactId: 'art_1' });
    expect(tenantOnly).toEqual(scopeOnly);
    expect(dual).toEqual(scopeOnly);

    for (const scope of [{ scopeId: 'open_1' }, { tenantId: 'open_1' }, { scopeId: 'open_1', tenantId: 'open_1' }]) {
      expect(parseDescriptor(baseDisabled(scope), 's', 'e')).toEqual({
        kind: 'disabled',
        scopeId: 'open_1',
        code: 'observations_turned_off',
        message: 'turned off',
      });
    }

    const invalidScopes: Record<string, unknown>[] = [
      {},
      { scopeId: '' },
      { tenantId: '' },
      { scopeId: 123 },
      { tenantId: null },
      { scopeId: 'a', tenantId: 'b' },
      { scopeId: '', tenantId: 't' },
      { scopeId: 's', tenantId: '' },
      { scopeId: null, tenantId: 't' },
      { scopeId: 's', tenantId: null },
      { scopeId: 123, tenantId: 't' },
      { scopeId: 's', tenantId: 123 },
    ];
    for (const badScope of invalidScopes) {
      expect(() => parseDescriptor(baseFull(badScope), 's', 'e')).toThrow('invalid_descriptor');
      expect(() => parseDescriptor(baseDisabled(badScope), 's', 'e')).toThrow('invalid_descriptor');
    }
  });

  it('enforces resolved scopeId across consecutive polls and disabled withdrawals', async () => {
    const fullBody = (scope: Record<string, unknown>, artifactId = 'art_1', revision = 1) =>
      Buffer.from(
        JSON.stringify({
          format: 'struct-config/1',
          scope: { ...scope, service: 's', environment: 'e', incarnation: 'i' },
          kind: 'full',
          result: { revision, artifactId },
          head: { revision },
          compressedBytes: 3,
          decodedBytes: 0,
          payloadSha256: '0'.repeat(64),
          serverNow: new Date().toISOString(),
        })
      );
    const disabledBody = (scope: Record<string, unknown>, code = 'observations_turned_off') =>
      Buffer.from(
        JSON.stringify({
          format: 'struct-config/1',
          scope: { ...scope, service: 's', environment: 'e' },
          kind: 'disabled',
          reason: { code, message: 'turned off' },
          serverNow: new Date().toISOString(),
        })
      );

    let nextDescriptor = fullBody({ tenantId: 'scope_1' });
    let artifactDownloads = 0;
    let packages = 0;
    const withdrawals: string[] = [];
    const failures: string[] = [];

    const client = new ConfigClient({
      apiUrl: 'http://api.test',
      apiKey: 'sk',
      service: 's',
      environment: 'e',
      identity: {},
      send: async (request) => {
        if (request.url.includes('/artifacts/')) {
          artifactDownloads++;
          return { ...ok(200), body: Buffer.from('abc') };
        }
        return { status: 200, headers: {}, body: nextDescriptor, overflow: false };
      },
      onPackage: () => {
        packages++;
        return null;
      },
      onDisabled: (w) => withdrawals.push(w.code),
      onSuccess: () => undefined,
      onFailure: (_reason, code) => failures.push(code),
    });

    // 1. Initial tenantId-only full install.
    await client.pollNow();
    expect({ packages, artifactDownloads, failures, withdrawals }).toEqual({
      packages: 1,
      artifactDownloads: 1,
      failures: [],
      withdrawals: [],
    });

    // 2. Dual-emission then scopeId-only for the same artifact share proof and need no download.
    nextDescriptor = fullBody({ scopeId: 'scope_1', tenantId: 'scope_1' });
    await client.pollNow();
    nextDescriptor = fullBody({ scopeId: 'scope_1' });
    await client.pollNow();
    expect({ packages, artifactDownloads, failures }).toEqual({ packages: 1, artifactDownloads: 1, failures: [] });

    // 3. Unequal dual-emission is rejected as invalid_descriptor.
    nextDescriptor = fullBody({ scopeId: 'scope_1', tenantId: 'scope_2' }, 'art_2', 2);
    await client.pollNow();
    expect(failures.at(-1)).toBe('invalid_descriptor');
    expect(artifactDownloads).toBe(1);

    // 4. Mismatched scopeId on a new full descriptor is rejected as wrong_scope without downloading.
    nextDescriptor = fullBody({ scopeId: 'scope_2' }, 'art_2', 2);
    await client.pollNow();
    expect(failures.at(-1)).toBe('wrong_scope');
    expect(artifactDownloads).toBe(1);

    // 5. Mismatched scopeId on a disabled descriptor is rejected as wrong_scope without withdrawing.
    nextDescriptor = disabledBody({ scopeId: 'scope_2' });
    await client.pollNow();
    expect(failures.at(-1)).toBe('wrong_scope');
    expect(withdrawals).toEqual([]);

    // 6. Matching scopeId-only disabled descriptor withdraws configuration cleanly.
    nextDescriptor = disabledBody({ scopeId: 'scope_1' });
    await client.pollNow();
    expect(withdrawals).toEqual(['observations_turned_off']);

    client.stop();
  });
});

describe('delivery', () => {
  it('waits for an unprepared funded batch and sends it before later ordinary batches', async () => {
    const sent: string[] = [];
    const later = Promise.withResolvers<void>();
    const delivery = new Delivery({
      endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test',
      send: async (request) => {
        const content = gunzipSync(request.body!).toString();
        sent.push(content);
        if (content === 'later') await later.promise;
        return ok();
      },
    });
    try {
      const credit = delivery.reserveCut([128, 128, 128])!;
      delivery.publishCut(credit, [0, 2]);
      expect(delivery.queued).toEqual({ batches: 2, bytes: 256 });
      let finished = false;
      const waiting = delivery.flush().then(() => { finished = true; });
      delivery.offer(Buffer.from('later'));
      await new Promise(resolve => setImmediate(resolve));
      expect(finished).toBe(false);
      expect(sent).toEqual([]);
      delivery.offerCut(credit, Buffer.from('first'));
      await new Promise(resolve => setImmediate(resolve));
      expect(finished).toBe(false);
      delivery.offerCut(credit, Buffer.from('second'));
      await waiting;
      expect(sent.slice(0, 2)).toEqual(['first', 'second']);
      expect(delivery.queued.batches).toBe(1);
      later.resolve();
      await delivery.flush();
      expect(sent).toEqual(['first', 'second', 'later']);
      expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
    } finally {
      later.resolve();
      delivery.stop();
    }
  });

  it('releases an unprepared cut at stop, including its waiting flush', async () => {
    const delivery = new Delivery({
      endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test',
      send: async () => { throw new Error('no request is allowed'); },
    });
    const credit = delivery.reserveCut([128, 128])!;
    delivery.publishCut(credit, [0, 1]);
    const waiting = delivery.flush();
    expect(delivery.flushersNow).toBeGreaterThan(0);
    delivery.stop();
    delivery.offerCut(credit, Buffer.from('never sent'));
    await waiting;
    expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
    expect(delivery.flushersNow).toBe(0);
  });

  it('admits at most MAX_QUEUED_BATCHES, counting batches still being compressed', async () => {
    const sent: Buffer[] = [];
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      send: async (request) => {
        sent.push(request.body!);
        return ok();
      },
    });
    for (let i = 0; i < MAX_QUEUED_BATCHES + 6; i++) delivery.offer(new Uint8Array(16));
    expect(delivery.queued.batches).toBe(MAX_QUEUED_BATCHES);
    expect(delivery.status.refused.queue_full).toBe(6);
    await delivery.flush();
    expect(sent).toHaveLength(MAX_QUEUED_BATCHES);
    expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
  });

  it('a flush takes over a send waiting out its backoff, and waits for no backoff itself', async () => {
    const answers = [503, 202];
    let attempts = 0;
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      random: () => 1,
      send: async () => ok(answers[attempts++] ?? 202),
    });
    delivery.offer(new Uint8Array(16));
    // The background send fails once and waits a 1 s backoff.
    while (attempts === 0) await new Promise((resolve) => setTimeout(resolve, 5));
    const started = Date.now();
    await delivery.flush();
    expect(Date.now() - started).toBeLessThan(500);
    expect(attempts).toBe(2);
    expect(delivery.queued.batches).toBe(0);
    expect(delivery.status.latest).toBe('ok');
  });

  it('reports the last attempt as latest, whatever the timestamps say', () => {
    const header = deliveryHeader({ okAt: 1_000, failureAt: 1_000, latest: 'failure', refused: {} }, {}, 2_000);
    expect(header).toContain('latest=failure');
  });

  it('an awaited flush keeps an otherwise idle process alive until the batch is delivered', async () => {
    const received: number[] = [];
    const url = await listen((req, res) => {
      const chunks: Buffer[] = [];
      req.on('data', (chunk: Buffer) => chunks.push(chunk));
      req.on('end', () => {
        received.push(Buffer.concat(chunks).length);
        // A slow ingest: the child has nothing else keeping it alive meanwhile.
        setTimeout(() => res.writeHead(202).end(), 300);
      });
    });
    const module = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'delivery.ts')).href;
    const httpModule = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'http.ts')).href;
    const script = `
      ${CHILD_LOAD}
      const deliveryModule = await load(${JSON.stringify(module)});
      const httpModuleNamespace = await load(${JSON.stringify(httpModule)});
      const { Delivery } = deliveryModule;
      const { nodeHttp } = httpModuleNamespace;
      if (typeof Delivery !== 'function' || typeof nodeHttp !== 'function') {
        console.log('IMPORT-MISS ' + JSON.stringify({ delivery: Object.keys(deliveryModule), http: Object.keys(httpModuleNamespace) }));
        process.exit(3);
      }
      const delivery = new Delivery({ endpoint: ${JSON.stringify(url)}, ingestKey: 'sk', userAgent: 'child', send: nodeHttp });
      delivery.offer(new Uint8Array(64));
      await delivery.flush();
      console.log(delivery.queued.batches === 0 && delivery.status.latest === 'ok' ? 'delivered' : 'not delivered');
    `;
    // Asynchronously: a synchronous child would block this process's fake ingest.
    const runChild = (): Promise<{ stdout: string; stderr: string; status: number | null; signal: NodeJS.Signals | null }> =>
      new Promise((resolve) => {
        const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
          cwd: join(here, '..', '..'),
          env: childEnv,
        });
        let stdout = '';
        let stderr = '';
        proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
        proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
        proc.on('close', (status, signal) => resolve({ stdout, stderr, status, signal }));
      });
    const started = Date.now();
    const child = await runChild();
    // Everything needed to tell a test-machinery failure from a process that exited mid-flush.
    const report = JSON.stringify({ ...child, ms: Date.now() - started, received }, null, 2);
    expect(child.stdout.trim(), report).toBe('delivered');
    expect(child.status, report).toBe(0);
    expect(received, report).toHaveLength(1);
  });
});

describe('delivery retries', () => {
  function scripted(answers: (number | [number, string])[], options: { onSend?: (request: HttpRequest) => void } = {}) {
    const delays: number[] = [];
    const timeouts: number[] = [];
    let mono = 0;
    let calls = 0;
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      random: () => 1,
      monotonic: () => mono,
      sleep: async (ms) => {
        delays.push(ms);
        mono += ms;
      },
      send: async (request) => {
        timeouts.push(request.timeoutMs);
        options.onSend?.(request);
        const answer = answers[calls++] ?? 202;
        const [status, retryAfter] = Array.isArray(answer) ? answer : [answer, undefined];
        return { status, headers: retryAfter ? { 'retry-after': retryAfter } : {}, body: Buffer.alloc(0), overflow: false };
      },
    });
    return {
      delivery,
      delays,
      timeouts,
      advance: (ms: number) => {
        mono += ms;
      },
    };
  }

  async function settle(delivery: Delivery): Promise<void> {
    for (let i = 0; i < 50 && delivery.queued.batches > 0; i++) await new Promise((resolve) => setTimeout(resolve, 5));
  }

  it('starts a batch\'s budget at its first attempt, not while it waits behind others', async () => {
    let advance: (ms: number) => void = () => undefined;
    const run = scripted([202, 503, 202], { onSend: () => advance(35_000) });
    advance = run.advance;
    run.delivery.offer(new Uint8Array(8));
    run.delivery.offer(new Uint8Array(8));
    await settle(run.delivery);
    // The second batch waited 35 s behind the first, failed once, and was still retried.
    expect(run.delivery.status.refused.retry_budget).toBeUndefined();
    expect(run.delivery.queued.batches).toBe(0);
  });

  it('never lets an attempt run past the budget', async () => {
    const run = scripted([503, 503, 202]);
    run.delivery.offer(new Uint8Array(8));
    await settle(run.delivery);
    // Backoffs of 1 s and 2 s: the third attempt has 57 s left, so its deadline is 10 s; then
    // with 55 s spent before an attempt, it would get 5 s.
    expect(run.timeouts.every((timeout) => timeout <= 10_000)).toBe(true);
    // The first attempt takes 56 s: the retry after a 1 s backoff has 3 s left.
    let first = true;
    let advanceLate: (ms: number) => void = () => undefined;
    const late = scripted([503, 202], {
      onSend: () => {
        if (first) advanceLate(56_000);
        first = false;
      },
    });
    advanceLate = late.advance;
    late.delivery.offer(new Uint8Array(8));
    await settle(late.delivery);
    expect(late.timeouts).toEqual([10_000, 3_000]);
  });

  it('keeps a server\'s Retry-After as asked, in both forms, and drops a batch whose wait the budget can\'t honor', async () => {
    const seconds = scripted([[429, '45'], 202]);
    seconds.delivery.offer(new Uint8Array(8));
    await settle(seconds.delivery);
    expect(seconds.delays[0]).toBeGreaterThanOrEqual(45_000);
    const date = scripted([[503, new Date(Date.now() + 40_000).toUTCString()], 202]);
    date.delivery.offer(new Uint8Array(8));
    await settle(date.delivery);
    expect(date.delays[0]).toBeGreaterThan(35_000);
    const beyond = scripted([[429, '120']]);
    beyond.delivery.offer(new Uint8Array(8));
    await settle(beyond.delivery);
    expect(beyond.delays).toEqual([]);
    expect(beyond.delivery.status.refused.retry_budget).toBe(1);
  });
});

describe('delivery admission by bytes', () => {
  it('plateaus at 32 MiB while compression is held up, and releases on success and on stop', async () => {
    const big = (): Uint8Array => new Uint8Array(randomBytes(5 * 1024 * 1024));
    // Occupy libuv's workers so compression waits behind them.
    const busy = Array.from({ length: 4 }, () => new Promise((resolve) => pbkdf2('p', 's', 400_000, 32, 'sha512', resolve)));
    const sent: number[] = [];
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      send: async (request) => {
        sent.push(request.body!.length);
        return ok();
      },
    });
    for (let i = 0; i < 8; i++) delivery.offer(big());
    expect(delivery.queued).toEqual({ batches: 6, bytes: 6 * 5 * 1024 * 1024 });
    expect(delivery.status.refused.queue_full).toBe(2);
    await Promise.all(busy);
    await delivery.flush();
    expect(sent).toHaveLength(6);
    expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
    // Admitted, then stopped before compression ends: the reservation is released.
    const compressions = (
      globalThis as unknown as Record<symbol, { observations?: { compressions?: { batches: number } } }>
    )[Symbol.for('@struct-ai/sdk.state/1')]!.observations!.compressions!;
    delivery.offer(big());
    delivery.stop();
    expect(compressions.batches).toBe(1);
    await expect.poll(() => compressions.batches, { interval: 10, timeout: 10_000 }).toBe(0);
    expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
  });
});

describe('delivery stop', () => {
  it('lets the process exit at once, with an ingest that never answers and a flush in progress', async () => {
    const url = await listen(() => {
      // Accepts the POST and never answers.
    });
    const module = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'delivery.ts')).href;
    const httpModule = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'http.ts')).href;
    const script = `
      ${CHILD_LOAD}
      const { Delivery } = await load(${JSON.stringify(module)});
      const { nodeHttp } = await load(${JSON.stringify(httpModule)});
      const delivery = new Delivery({ endpoint: ${JSON.stringify(url)}, ingestKey: 'sk', userAgent: 'child', send: nodeHttp });
      delivery.offer(new Uint8Array(64));
      void delivery.flush();
      setTimeout(() => { delivery.stop(); console.log('stopped'); }, 100);
    `;
    const started = Date.now();
    const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
      const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
        cwd: join(here, '..', '..'),
        env: childEnv,
      });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ stdout, stderr, status }));
    });
    expect(child.stdout.trim(), child.stderr).toBe('stopped');
    expect(child.status, child.stderr).toBe(0);
    // tsx startup included; far under the 10 s attempt timeout.
    expect(Date.now() - started).toBeLessThan(5_000);
  });
});

describe('review round three: delivery and HTTP', () => {
  it('reads the status of an oversized response before closing it', async () => {
    const url = await listen((req, res) => {
      const status = req.url?.includes('accepted') ? 202 : req.url?.includes('bad') ? 400 : 200;
      res.writeHead(status, { 'content-type': 'application/json' });
      res.write(' '.repeat(8 * 1024));
      // The body keeps coming: the client stops reading at its limit.
      setTimeout(() => res.end(' '.repeat(8 * 1024)), 200).unref();
    });
    for (const [path, status] of [
      ['/ok', 200],
      ['/bad', 400],
      ['/accepted', 202],
    ] as const) {
      const response = await nodeHttp({ method: 'GET', url: url + path, headers: {}, timeoutMs: 2_000, maxBytes: 1024 });
      expect(response).toMatchObject({ status, overflow: true });
    }
  });

  it('sends an oversized 400 or 202 answer once, never again', async () => {
    for (const status of [400, 202]) {
      let posts = 0;
      const url = await listen((req, res) => {
        posts++;
        req.resume();
        res.writeHead(status);
        res.write(' '.repeat(16 * 1024));
        setTimeout(() => res.end(), 200).unref();
      });
      const delivery = new Delivery({ endpoint: url, ingestKey: 'sk', userAgent: 'test', send: nodeHttp });
      delivery.offer(new Uint8Array(8));
      await delivery.flush();
      await new Promise((resolve) => setTimeout(resolve, 300));
      expect(posts).toBe(1);
      expect(delivery.status.refused.rejected ?? 0).toBe(status === 400 ? 1 : 0);
      delivery.stop();
    }
  });

  it("never sends again before the server's Retry-After, across a flush", async () => {
    const posts: number[] = [];
    const url = await listen((req, res) => {
      posts.push(Date.now());
      req.resume();
      res.writeHead(429, { 'retry-after': '45' }).end();
    });
    const delivery = new Delivery({ endpoint: url, ingestKey: 'sk', userAgent: 'test', send: nodeHttp, monotonic: () => 0 });
    // A flush that gets the 429 leaves the batch queued; the next flush doesn't send it early.
    delivery.offer(new Uint8Array(8));
    await delivery.flush();
    expect(posts).toHaveLength(1);
    await delivery.flush();
    await new Promise((resolve) => setTimeout(resolve, 200));
    expect(posts).toHaveLength(1);
    expect(delivery.queued.batches).toBe(1);
    delivery.stop();
  });

  it('a public flush that times out lets an otherwise idle process exit', async () => {
    const url = await listen(() => {
      // Accepts the POST and never answers.
    });
    const deliveryModule = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'delivery.ts')).href;
    const httpModule = pathToFileURL(join(here, '..', '..', 'src', 'observations', 'runtime', 'http.ts')).href;
    const flushModule = pathToFileURL(join(here, '..', '..', 'src', 'flush.ts')).href;
    const script = `
      ${CHILD_LOAD}
      const { Delivery } = await load(${JSON.stringify(deliveryModule)});
      const { nodeHttp } = await load(${JSON.stringify(httpModule)});
      const { registerFlushable, flushStructComponents } = await load(${JSON.stringify(flushModule)});
      const delivery = new Delivery({ endpoint: ${JSON.stringify(url)}, ingestKey: 'sk', userAgent: 'child', send: nodeHttp });
      // As the runtime's flushWithin: this caller's wait ends at its deadline.
      const flushWithin = (ms) => {
        const wait = delivery.flushWait();
        let late = false;
        const deadline = setTimeout(() => { late = true; wait.drop(); }, ms);
        deadline.unref();
        return wait.done.then(() => { clearTimeout(deadline); return !late; });
      };
      registerFlushable({ forceFlush: () => delivery.flush(), flushWithin }, 'observations');
      delivery.offer(new Uint8Array(64));
      const started = Date.now();
      const settled = await flushStructComponents(200);
      console.log('flush', settled, Date.now() - started);
    `;
    const started = Date.now();
    const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
      const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
        cwd: join(here, '..', '..'),
        env: childEnv,
      });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ stdout, stderr, status }));
    });
    expect(child.status, child.stderr).toBe(0);
    // The flush returns at its 200 ms deadline (the component dropping this caller there counts as
    // settled for the registry), with the batch still unsent.
    const [, took] = /^flush (?:true|false) (\d+)$/.exec(child.stdout.trim()) ?? [];
    expect(Number(took)).toBeGreaterThanOrEqual(190);
    expect(Number(took)).toBeLessThan(1_000);
    // The idle process then exits: tsx startup included, far under the 10 s attempt timeout.
    expect(Date.now() - started).toBeLessThan(5_000);
  });
});

describe('review round four: flush waiters and the sender', () => {
  it('expired flush callers are released under continuous traffic, and a longer flush still delivers', async () => {
    let sends = 0;
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      send: async () => {
        await new Promise((resolve) => setTimeout(resolve, 30));
        sends++;
        return ok();
      },
    });
    let offered = 0;
    const traffic = setInterval(() => {
      delivery.offer(new Uint8Array(8));
      offered++;
    }, 5);
    try {
      for (let i = 0; i < 40; i++) {
        const wait = delivery.flushWait();
        await new Promise((resolve) => setTimeout(resolve, 10));
        wait.drop();
        expect(delivery.queued.batches).toBeLessThanOrEqual(64);
      }
      await delivery.flush();
    } finally {
      clearInterval(traffic);
    }
    // No finished or expired caller is still subscribed to the sender: under continuous traffic the
    // sender's run may never end, so a reaction on it would keep each caller's batches reachable.
    expect(delivery.flushersNow).toBe(0);
    await delivery.flush();
    expect(delivery.flushersNow).toBe(0);
    expect(sends + (delivery.status.refused.queue_full ?? 0)).toBe(offered);
    delivery.stop();
  });

  it('a sender that fails unexpectedly drops and counts its batches, and rejects nothing', async () => {
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    try {
      const delivery = new Delivery({
        endpoint: 'http://ingest.test',
        ingestKey: 'sk',
        userAgent: 'test',
        send: async () => ok(),
        monotonic: () => {
          throw new Error('performance.now replaced');
        },
      });
      delivery.offer(new Uint8Array(8));
      delivery.offer(new Uint8Array(8));
      for (let i = 0; i < 50 && delivery.queued.batches > 0; i++) await new Promise((resolve) => setTimeout(resolve, 5));
      expect(delivery.queued).toEqual({ batches: 0, bytes: 0 });
      expect(delivery.status.refused.sender_failed).toBe(2);
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
  });
});

describe('review round six: compression waits and the delivery header', () => {
  it('flush callers that expire while compression waits behind busy workers are released', async () => {
    const busy = Array.from({ length: 4 }, () => new Promise((resolve) => pbkdf2('p', 's', 400_000, 32, 'sha512', resolve)));
    let sends = 0;
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      send: async () => {
        sends++;
        return ok();
      },
    });
    for (let i = 0; i < 4; i++) delivery.offer(new Uint8Array(randomBytes(64 * 1024)));
    for (let i = 0; i < 30; i++) delivery.flushWait().drop();
    // Compression is still pending: no expired caller is left waiting on it.
    expect(delivery.queued.batches).toBe(4);
    expect(delivery.flushersNow).toBe(0);
    await Promise.all(busy);
    await delivery.flush();
    expect(sends).toBe(4);
    expect(delivery.flushersNow).toBe(0);
    delivery.stop();
  });

  it('reports no negative age after the wall clock moves back', () => {
    expect(deliveryHeader({ okAt: 10_000, latest: 'ok' } as Parameters<typeof deliveryHeader>[0], {}, 5_000)).toContain('ok_age=0.0');
  });
});

describe('review round seven: shared compression reservations and output growth', () => {
  it('a stopped delivery keeps its pending compressions reserved for the next one, and never sends them', async () => {
    const busy = Array.from({ length: 4 }, () => new Promise((resolve) => pbkdf2('p', 's', 400_000, 32, 'sha512', resolve)));
    const sent: string[] = [];
    const make = (name: string): Delivery =>
      new Delivery({
        endpoint: 'http://ingest.test',
        ingestKey: 'sk',
        userAgent: name,
        send: async () => {
          sent.push(name);
          return ok();
        },
      });
    const first = make('first');
    for (let i = 0; i < 6; i++) first.offer(new Uint8Array(randomBytes(5 * 1024 * 1024)));
    // A short shutdown: the gzip jobs can't be cancelled, so their input stays reserved.
    first.stop();
    const second = make('second');
    second.offer(new Uint8Array(randomBytes(5 * 1024 * 1024)));
    expect(second.status.refused.queue_full).toBe(1);
    await Promise.all(busy);
    for (let i = 0; i < 50 && first.queued.batches > 0; i++) await new Promise((resolve) => setTimeout(resolve, 20));
    expect(first.queued).toEqual({ batches: 0, bytes: 0 });
    // The jobs ended: the reservation is free again, and the stopped delivery sent nothing.
    second.offer(new Uint8Array(randomBytes(1024)));
    await second.flush();
    expect(sent).toEqual(['second']);
    second.stop();
  });

  it('never queues past the byte cap when gzip grows the input', async () => {
    const delivery = new Delivery({ endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test', send: async () => ok() });
    // Eight 4 MiB incompressible batches: exactly 32 MiB admitted; gzip makes each a little larger.
    for (let i = 0; i < 8; i++) delivery.offer(new Uint8Array(randomBytes(4 * 1024 * 1024)));
    expect(delivery.queued.bytes).toBe(32 * 1024 * 1024);
    let peak = 0;
    for (let i = 0; i < 200 && (delivery.status.refused.queue_full ?? 0) + 0 < 1; i++) {
      peak = Math.max(peak, delivery.queued.bytes);
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    peak = Math.max(peak, delivery.queued.bytes);
    expect(peak).toBeLessThanOrEqual(32 * 1024 * 1024);
    expect(delivery.status.refused.queue_full).toBeGreaterThanOrEqual(1);
    delivery.stop();
  });
});

describe('review round nine: compression cleanup and flush ownership', () => {
  it('a replaced Math.max during compression rejects nothing and frees the reservation', async () => {
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    const max = Math.max;
    try {
      const busy = Array.from({ length: 4 }, () => new Promise((resolve) => pbkdf2('p', 's', 200_000, 32, 'sha512', resolve)));
      const first = new Delivery({ endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'first', send: async () => ok() });
      first.offer(new Uint8Array(randomBytes(64 * 1024)));
      first.stop();
      Math.max = () => {
        throw new Error('replaced Math.max');
      };
      await Promise.all(busy);
      for (let i = 0; i < 50 && first.queued.batches > 0; i++) await new Promise((resolve) => setTimeout(resolve, 10));
      Math.max = max;
      expect(first.queued).toEqual({ batches: 0, bytes: 0 });
      let sends = 0;
      const second = new Delivery({
        endpoint: 'http://ingest.test',
        ingestKey: 'sk',
        userAgent: 'second',
        send: async () => {
          sends++;
          return ok();
        },
      });
      second.offer(new Uint8Array(1024));
      await second.flush();
      expect(sends).toBe(1);
      second.stop();
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      Math.max = max;
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
  });

  it('a flush owns only the batches queued or compressing when it starts', async () => {
    const busy = Array.from({ length: 4 }, () => new Promise((resolve) => pbkdf2('p', 's', 200_000, 32, 'sha512', resolve)));
    const sent: number[] = [];
    const delivery = new Delivery({
      endpoint: 'http://ingest.test',
      ingestKey: 'sk',
      userAgent: 'test',
      send: async (request) => {
        const size = request.body!.length;
        // The later (larger) batch's send never answers: a flush that waited for it would never end.
        if (size > 1_000_000) return new Promise<never>(() => undefined);
        sent.push(size);
        return ok();
      },
    });
    // The flush's batch is small, so it compresses (and is queued) before the later, larger one.
    delivery.offer(new Uint8Array(randomBytes(16 * 1024)));
    const flush = delivery.flushWait();
    delivery.offer(new Uint8Array(randomBytes(2 * 1024 * 1024)));
    await Promise.all(busy);
    const outcome = await Promise.race([flush.done.then(() => 'done'), new Promise((resolve) => setTimeout(() => resolve('waiting'), 2_000))]);
    expect(outcome).toBe('done');
    expect(sent).toHaveLength(1);
    delivery.stop();
  });
});

describe('review round ten: response listeners', () => {
  it('reads responses with Buffer.concat replaced, without throwing into Node', async () => {
    const url = await listen((req, res) => {
      res.writeHead(200);
      res.write(' '.repeat(req.url?.includes('big') ? 4096 : 16));
      setTimeout(() => res.end(), 100).unref();
    });
    const concat = Buffer.concat;
    let calls = 0;
    const uncaught: unknown[] = [];
    const onUncaught = (error: unknown): void => {
      uncaught.push(error);
    };
    process.on('uncaughtException', onUncaught);
    try {
      const ordinary = nodeHttp({ method: 'GET', url: url + '/small', headers: {}, timeoutMs: 2_000, maxBytes: 1024 });
      const oversized = nodeHttp({ method: 'GET', url: url + '/big', headers: {}, timeoutMs: 2_000, maxBytes: 1024 });
      // Only calls from the runtime's own code count (and throw); anything else runs the original.
      Buffer.concat = ((...args: Parameters<typeof Buffer.concat>) => {
        if ((new Error().stack ?? '').includes('/observations/runtime/')) {
          calls++;
          throw new Error('replaced Buffer.concat');
        }
        return concat(...args);
      }) as typeof Buffer.concat;
      const [small, big] = await Promise.all([ordinary, oversized]);
      expect(small).toMatchObject({ status: 200, overflow: false });
      expect(small.body.length).toBe(16);
      expect(big).toMatchObject({ status: 200, overflow: true });
    } finally {
      Buffer.concat = concat;
      process.off('uncaughtException', onUncaught);
    }
    expect(calls).toBe(0);
    expect(uncaught).toEqual([]);
  });
});

describe('review round eleven: request ownership and imports without WebAssembly', () => {
  async function withContextManager<T>(manager: ContextManager, body: () => Promise<T>): Promise<T> {
    context.disable();
    context.setGlobalContextManager(manager);
    try {
      return await body();
    } finally {
      context.disable();
    }
  }

  const base = new AsyncLocalStorageContextManager();
  const callsThenThrows: ContextManager = {
    active: () => ROOT_CONTEXT,
    with: (_context, fn, thisArg, ...args) => {
      Reflect.apply(fn, thisArg, args);
      throw new Error('context manager failed after the callback');
    },
    bind: (_context, target) => target,
    enable() {
      return this;
    },
    disable() {
      return this;
    },
  };
  const callsTwice: ContextManager = {
    active: () => ROOT_CONTEXT,
    with: (_context, fn, thisArg, ...args) => {
      Reflect.apply(fn, thisArg, args);
      return Reflect.apply(fn, thisArg, args);
    },
    bind: (_context, target) => target,
    enable() {
      return this;
    },
    disable() {
      return this;
    },
  };

  it.each([
    ['calls back, then throws', callsThenThrows],
    ['calls back twice', callsTwice],
  ] as const)('owns exactly one request when the context manager %s', async (_label, manager) => {
    let requests = 0;
    const url = await listen((req, res) => {
      requests++;
      req.resume();
      res.end('ok');
    });
    const uncaught: unknown[] = [];
    const onUncaught = (error: unknown): void => {
      uncaught.push(error);
    };
    process.on('uncaughtException', onUncaught);
    try {
      await withContextManager(manager, async () => {
        for (let i = 0; i < 5; i++) {
          const response = await nodeHttp({ method: 'GET', url, headers: {}, timeoutMs: 2_000, maxBytes: 1024 });
          expect(response.status).toBe(200);
        }
        // A refused connection settles as a transport failure, never as an uncaught error.
        const refused = await nodeHttp({ method: 'GET', url: 'http://127.0.0.1:1', headers: {}, timeoutMs: 2_000, maxBytes: 1024 }).catch(
          (error: unknown) => error
        );
        expect(refused).toBeInstanceOf(HttpFailure);
      });
      await new Promise((resolve) => setTimeout(resolve, 50));
    } finally {
      process.off('uncaughtException', onUncaught);
    }
    expect(requests).toBe(5);
    expect(uncaught).toEqual([]);
    // After restoring an ordinary manager, requests work as before.
    context.setGlobalContextManager(base.enable());
    try {
      expect((await nodeHttp({ method: 'GET', url, headers: {}, timeoutMs: 2_000, maxBytes: 1024 })).status).toBe(200);
    } finally {
      context.disable();
    }
  });

  // On Node 22, importing `node:http` as an ES module with no WebAssembly already fails without
  // the SDK: Node loads undici, whose HTTP parser is WebAssembly. The packed edge checks run that
  // control on every Node line.
  it.skipIf(process.versions.node.startsWith('22.'))('imports and runs the SDK in a process with no WebAssembly', async () => {
    const api = await listen((req, res) => {
      req.resume();
      res.writeHead(404).end();
    });
    const indexModule = pathToFileURL(join(here, '..', '..', 'src', 'index.ts')).href;
    const script = `
      delete globalThis.WebAssembly;
      const unhandled = [];
      process.on('unhandledRejection', (reason) => unhandled.push(String(reason)));
      ${CHILD_LOAD}
      const { StructSDK } = await load(${JSON.stringify(indexModule)});
      const off = new StructSDK();
      off.init({ ingestKey: 'sk-test', endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: 'no-wasm', environment: 'test', observations: false });
      const on = new StructSDK();
      on.init({ ingestKey: 'sk-test', endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: 'no-wasm', environment: 'test' });
      await on._observations?.ready;
      await new Promise((resolve) => setTimeout(resolve, 100));
      console.log(JSON.stringify({ offRuntime: off._observations !== undefined, onCapturing: on._observations?.capturingNow ?? null, unhandled }));
      await on.shutdown(200);
      await off.shutdown(200);
    `;
    const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
      const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], { cwd: join(here, '..', '..'), env: childEnv });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ stdout, stderr, status }));
    });
    expect(child.status, child.stderr).toBe(0);
    const line = child.stdout.trim().split('\n').at(-1)!;
    expect(JSON.parse(line)).toEqual({ offRuntime: false, onCapturing: false, unhandled: [] });
  });
});

describe('review round twelve: optional capabilities at import', () => {
  it('imports and runs the SDK when a preloaded DOMException shim throws on lookup', async () => {
    const api = await listen((req, res) => {
      req.resume();
      res.writeHead(404).end();
    });
    const indexModule = pathToFileURL(join(here, '..', '..', 'src', 'index.ts')).href;
    const script = `
      Object.defineProperty(globalThis, 'DOMException', {
        configurable: true,
        get() {
          throw new Error('DOMException shim failed');
        },
      });
      const unhandled = [];
      process.on('unhandledRejection', (reason) => unhandled.push(String(reason)));
      ${CHILD_LOAD}
      const { StructSDK } = await load(${JSON.stringify(indexModule)});
      const off = new StructSDK();
      off.init({ ingestKey: 'sk-test', endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: 'shim', environment: 'test', observations: false });
      await new Promise((resolve) => setTimeout(resolve, 50));
      console.log(JSON.stringify({ offRuntime: off._observations !== undefined, unhandled }));
      await off.shutdown(200);
    `;
    const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
      const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], { cwd: join(here, '..', '..'), env: childEnv });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ stdout, stderr, status }));
    });
    expect(child.status, child.stderr).toBe(0);
    const line = child.stdout.trim().split('\n').at(-1)!;
    expect(JSON.parse(line)).toEqual({ offRuntime: false, unhandled: [] });
  });
});

describe('review round thirteen: deadlines with timers replaced', () => {
  it('settles and closes every request when the app replaces setTimeout after startup', async () => {
    const sockets = new Set<import('node:net').Socket>();
    const server = (await import('node:net')).createServer((socket) => {
      // Accepts and holds the connection: it reads the request (so a close is seen) and never answers.
      sockets.add(socket);
      socket.resume();
      socket.on('close', () => sockets.delete(socket));
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const url = `http://127.0.0.1:${(server.address() as { port: number }).port}/held`;
    const original = globalThis.setTimeout;
    let calls = 0;
    (globalThis as { setTimeout: unknown }).setTimeout = function (...args: unknown[]) {
      if ((new Error().stack ?? '').split('\n')[2]?.includes('/observations/runtime/')) {
        calls++;
        throw new Error('replaced setTimeout');
      }
      return Reflect.apply(original, globalThis, args);
    };
    const uncaught: unknown[] = [];
    const onUncaught = (error: unknown): void => {
      uncaught.push(error);
    };
    process.on('uncaughtException', onUncaught);
    let outcomes: unknown[];
    try {
      outcomes = await Promise.all(
        Array.from({ length: 5 }, () =>
          nodeHttp({ method: 'GET', url, headers: {}, timeoutMs: 200, maxBytes: 1024 }).then(
            () => 'answered',
            (error: unknown) => (error instanceof HttpFailure ? error.code : String(error))
          )
        )
      );
    } finally {
      globalThis.setTimeout = original;
      process.off('uncaughtException', onUncaught);
    }
    expect(calls).toBe(0);
    expect(outcomes).toEqual(['timeout', 'timeout', 'timeout', 'timeout', 'timeout']);
    // Every held connection closes with its request.
    for (let i = 0; i < 50 && sockets.size > 0; i++) await new Promise((resolve) => original(resolve, 20));
    expect(sockets.size).toBe(0);
    expect(uncaught).toEqual([]);
    server.close();
  });
});

describe('review round fourteen: headers and imports', () => {
  it('builds the delivery header with the array iterator, Math, toFixed, RegExp test, sort, join and push replaced', () => {
    const status = { okAt: 1_000, failureAt: 3_000, failure: 'http_400', latest: 'failure' as const, refused: {} };
    const expected = deliveryHeader(status, { rejected: 1, queue_full: 2, 'Bad Reason': 3, zero: 0 }, 4_500);
    expect(expected).toBe('v=1; ok_age=3.5; failure_age=1.5; failure=http_400; latest=failure; refused=queue_full:2,rejected:1');
    const replaced: [object, PropertyKey, PropertyDescriptor][] = [];
    const replace = (target: object, key: PropertyKey): void => {
      // By index: `push` itself is among the replaced methods.
      replaced[replaced.length] = [target, key, Object.getOwnPropertyDescriptor(target, key)!];
      Object.defineProperty(target, key, {
        configurable: true,
        writable: true,
        value() {
          throw new Error(`replaced ${String(key)}`);
        },
      });
    };
    let header: string | undefined;
    try {
      for (const key of ['min', 'max', 'round', 'floor']) replace(Math, key);
      replace(Number.prototype, 'toFixed');
      replace(RegExp.prototype, 'test');
      const arrayKeys = ['sort', 'join', 'push', 'map', 'filter'];
      for (let i = 0; i < arrayKeys.length; i++) replace(Array.prototype, arrayKeys[i]);
      replace(Array.prototype, Symbol.iterator);
      header = deliveryHeader(status, { rejected: 1, queue_full: 2, 'Bad Reason': 3, zero: 0 }, 4_500);
    } finally {
      for (let i = replaced.length - 1; i >= 0; i--) Object.defineProperty(replaced[i][0], replaced[i][1], replaced[i][2]);
    }
    expect(header).toBe(expected);
  });

  it('imports the SDK when a preloaded timer unref getter throws', async () => {
    const indexModule = pathToFileURL(join(here, '..', '..', 'src', 'index.ts')).href;
    const script = `
      const proto = Object.getPrototypeOf(setTimeout(() => undefined, 0));
      Object.defineProperty(proto, 'unref', { configurable: true, get() { throw new Error('unref shim failed'); } });
      const unhandled = [];
      process.on('unhandledRejection', (reason) => unhandled.push(String(reason)));
      ${CHILD_LOAD}
      const { StructSDK } = await load(${JSON.stringify(indexModule)});
      const sdk = new StructSDK();
      await new Promise((resolve) => setTimeout(resolve, 50).ref());
      console.log(JSON.stringify({ imported: typeof StructSDK === 'function', runtime: sdk._observations !== undefined, unhandled }));
    `;
    const started = Date.now();
    const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
      const proc = spawn(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], { cwd: join(here, '..', '..'), env: childEnv });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ stdout, stderr, status }));
    });
    expect(child.status, child.stderr).toBe(0);
    expect(JSON.parse(child.stdout.trim().split('\n').at(-1)!)).toEqual({ imported: true, runtime: false, unhandled: [] });
    // Importing started nothing that kept the process alive.
    expect(Date.now() - started).toBeLessThan(20_000);
  });
});

describe('response endings', () => {
  it('settles a response cut off mid-body as a transport error and a silent server at its deadline, and nothing escapes', async () => {
    const url = await listen((req, res) => {
      if (req.url?.startsWith('/partial')) {
        // Headers and part of the body, then the connection drops.
        res.writeHead(200, { 'content-length': '100' });
        res.write('part');
        setTimeout(() => res.socket?.destroy(), 20);
        return;
      }
      if (req.url?.startsWith('/hang')) return;
      res.end('ok');
    });
    const uncaught: unknown[] = [];
    const onUncaught = (error: unknown): void => {
      uncaught.push(error);
    };
    process.on('uncaughtException', onUncaught);
    let outcomes: unknown[];
    try {
      const send = (path: string, timeoutMs: number) =>
        nodeHttp({ method: 'POST', url: `${url}${path}`, headers: {}, body: Buffer.from('batch'), timeoutMs, maxBytes: 1024 }).then(
          (response) => `${response.status} ${response.body.toString()}`,
          (error: unknown) => (error instanceof HttpFailure ? error.code : String(error))
        );
      outcomes = await Promise.all([send('/ok', 2000), send('/partial', 2000), send('/hang', 300)]);
      // Anything Node scheduled for those requests has run.
      await new Promise((resolve) => setTimeout(resolve, 100));
    } finally {
      process.off('uncaughtException', onUncaught);
    }
    expect(outcomes).toEqual(['200 ok', 'transport_error', 'timeout']);
    expect(uncaught).toEqual([]);
  });
});
