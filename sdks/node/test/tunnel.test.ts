import { execFile, execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer as createHttpServer, type IncomingHttpHeaders } from 'node:http';
import { createServer } from 'node:https';
import { connect, type AddressInfo, type Server, type Socket } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { expect, it } from 'vitest';
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf } from './helpers/otlp-sink.js';

const run = promisify(execFile);
const flags = ['--unhandled-rejections=strict', '--import', 'tsx', '--input-type=module', '-e'];

it('aborts before assignment and during negotiation without calling replaced cleanup methods', async () => {
  await run(
    process.execPath,
    [
      ...flags,
      `
    import { Agent, createServer } from 'node:http';
    import assert from 'node:assert/strict';
    import { observationTransport } from './src/observations/runtime/http.ts';
    const proxy = createServer();
    await new Promise(ok => proxy.listen(0, '127.0.0.1', ok));
    const base = 'http://127.0.0.1:' + proxy.address().port;
    const tls = base.replace('http:', 'https:');
    let calls = 0;
    Agent.prototype.destroy = () => { calls++; throw Error('unexpected cleanup'); };
    async function cancel(url, env, signal) {
      const send = observationTransport(url, url, env);
      await assert.rejects(send({ method: 'GET', url, signal, headers: {}, maxBytes: 32,
        timeoutMs: 3000, holdProcess: true }), {code: 'aborted'});
    }
    await cancel(base, {}, AbortSignal.abort());
    await cancel(tls, {}, AbortSignal.abort());
    await cancel('http://collector.test', { HTTP_PROXY: base }, AbortSignal.abort());
    for (const connected of [false, true]) {
      const stop = new AbortController();
      const closed = new Promise(ok => proxy.once('connect', (_, peer) => {
        peer.on('close', ok).on('end', () => peer.end()).resume();
        if (!connected) return stop.abort();
        peer.once('data', () => stop.abort());
        peer.write('HTTP/1.1 200 OK\\r\\n\\r\\n');
      }));
      await cancel(tls, { HTTPS_PROXY: base }, stop.signal);
      await closed;
    }
    await new Promise(ok => proxy.close(ok));
    assert.equal(calls, 0);
  `,
    ],
    { timeout: 12000, env: { PATH: process.env.PATH } },
  );
}, 15000);

function identity(directory: string, name: string, alternative: string) {
  const key = join(directory, name);
  const cert = `${key}.pem`;
  execFileSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'ec',
      '-pkeyopt',
      'ec_paramgen_curve:prime256v1',
      '-nodes',
      '-days',
      '1',
      '-subj',
      `/CN=${name}`,
      '-addext',
      `subjectAltName=${alternative}`,
      '-out',
      cert,
      '-keyout',
      key,
    ],
    { stdio: 'ignore' },
  );
  return { key: readFileSync(key), cert: readFileSync(cert) };
}

it('forwards HTTP in absolute form only after verifying the HTTPS proxy identity', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'node-forward-'));
  const origin = createHttpServer((_, res) => res.end());
  let direct = 0;
  origin.on('connection', () => direct++);
  await new Promise<void>((ok) => origin.listen(0, '127.0.0.1', ok));
  const host = `127.0.0.1:${(origin.address() as AddressInfo).port}`;
  const url = `http://${host}`;
  try {
    const trusted = identity(dir, 'proxy', 'IP:127.0.0.1');
    const wrong = identity(dir, 'other', 'DNS:other.test');
    for (const mode of ['trusted', 'untrusted', 'wrong-name']) {
      const requests = new Map<string, { headers: IncomingHttpHeaders; body: Buffer }>();
      const proxy = createServer(mode === 'wrong-name' ? wrong : trusted, (req, res) => {
        const chunks: Buffer[] = [];
        req.on('data', (chunk) => chunks.push(chunk));
        req.on('end', () => {
          requests.set(req.url!, { headers: req.headers, body: Buffer.concat(chunks) });
          res.end();
        });
      });
      let attempts = 0;
      proxy.on('connection', () => attempts++);
      await new Promise<void>((ok) => proxy.listen(0, '127.0.0.1', ok));
      try {
        await run(
          process.execPath,
          [
            ...flags,
            `
          import assert from 'node:assert/strict';
          import { MeterProvider } from '@opentelemetry/sdk-metrics';
          import { StructSDK, structMetricReader } from './src/index.ts';
          import { observationTransport } from './src/observations/runtime/http.ts';
          const endpoint = process.env.RECEIVER;
          const target = { endpoint, ingestKey: 'pk-sample' };
          const sdk = new StructSDK();
          sdk.init({ ...target, instrumentations: false });
          sdk.getTracer().startSpan('dispatch').end();
          sdk.getLogger().emit({ body: 'sent' });
          const meters = new MeterProvider({ readers: [structMetricReader(target)] });
          meters.getMeter('app').createCounter('orders').add(4);
          const send = observationTransport(endpoint, endpoint);
          for (const method of ['GET', 'POST']) {
            const result = send({ method, url: endpoint + (method === 'GET' ? '/config?v=1' : '/batch'),
              headers: method === 'GET' ? { authorization: 'Bearer sample' } : { 'x-struct-ingest-key': target.ingestKey },
              timeoutMs: 3000, maxBytes: 32, holdProcess: true });
            if (process.env.MODE === 'trusted') assert.equal((await result).status, 200);
            else await assert.rejects(result, { code: 'transport_error' });
          }
          await Promise.all([sdk.shutdown(), meters.shutdown()]);
        `,
          ],
          {
            timeout: 16000,
            env: {
              PATH: process.env.PATH,
              MODE: mode,
              RECEIVER: url,
              HTTP_PROXY: `https://user:pass@127.0.0.1:${(proxy.address() as AddressInfo).port}`,
              NODE_EXTRA_CA_CERTS: join(dir, mode === 'trusted' ? 'proxy.pem' : 'other.pem'),
            },
          },
        );
        expect(attempts).toBeGreaterThan(0);
        expect(direct).toBe(0);
        if (mode !== 'trusted') {
          expect(requests.size).toBe(0);
          continue;
        }
        expect(requests.size).toBe(5);
        for (const [target, { headers }] of requests) {
          expect(headers.host).toBe(host);
          expect(headers['proxy-authorization']).toBe(`Basic ${Buffer.from('user:pass').toString('base64')}`);
          if (target === `${url}/config?v=1`) expect(headers.authorization).toBe('Bearer sample');
          else expect(headers['x-struct-ingest-key']).toBe('pk-sample');
        }
        expect(requests.has(`${url}/config?v=1`)).toBe(true);
        expect(requests.has(`${url}/batch`)).toBe(true);
        const payload = (signal: string) => requests.get(`${url}/v1/${signal}`)!.body;
        expect(itemsOf(decodeTraces(payload('traces')))[0].name).toBe('dispatch');
        expect(itemsOf(decodeLogs(payload('logs')))[0].body).toBe('sent');
        expect(itemsOf(decodeMetrics(payload('metrics')))[0].values).toEqual([4]);
      } finally {
        proxy.closeAllConnections();
        proxy.close();
      }
    }
  } finally {
    origin.closeAllConnections();
    origin.close();
    rmSync(dir, { recursive: true, force: true });
  }
}, 55000);

it('keeps HTTPS credentials on their own hop and requires Node to trust both peers', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'node-tunnel-'));
  const peers = new Set<Socket>();
  const endpoints: Server[] = [];
  async function listen(server: Server) {
    endpoints.push(server);
    server.on('connection', (socket) => {
      peers.add(socket);
      socket.on('close', () => peers.delete(socket));
    });
    await new Promise<void>((ok) => server.listen(0, '127.0.0.1', ok));
    return (server.address() as AddressInfo).port;
  }
  try {
    const upstream = identity(dir, 'receiver', 'DNS:localhost');
    const gateway = identity(dir, 'gateway', 'IP:127.0.0.1');
    const delivered: string[] = [];
    const errors: string[] = [];
    const port = await listen(
      createServer(upstream, (req, res) => {
        req.resume();
        if (req.headers['proxy-authorization']) errors.push('gateway credential inside tunnel');
        if (
          req.headers.authorization !== 'Bearer sample' &&
          req.headers['x-struct-ingest-key'] !== 'pk-sample'
        )
          errors.push('missing destination credential');
        delivered.push(req.url!);
        res.end();
      }),
    );
    const proxy = createServer(gateway);
    let deny = false;
    let connections = 0;
    proxy.on('connect', (req, client, data) => {
      connections++;
      if (
        req.url !== `localhost:${port}` ||
        data.length ||
        req.headers.authorization ||
        req.headers['x-struct-ingest-key']
      )
        errors.push('origin content in CONNECT');
      if (req.headers['proxy-authorization'] !== 'Basic ' + Buffer.from('user:pass').toString('base64'))
        errors.push('gateway credential absent');
      if (deny) return client.end('HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n');
      const server = connect(port, '127.0.0.1', () => {
        client.write('HTTP/1.1 200 OK\r\n\r\n');
        client.pipe(server).pipe(client);
      });
      client.on('error', () => server.destroy()).on('close', () => server.destroy());
      server.on('error', () => client.destroy());
    });
    const address = await listen(proxy);
    const trust = join(dir, 'roots.pem');
    async function probe(roots: Buffer[], expected: boolean) {
      writeFileSync(trust, Buffer.concat(roots));
      await run(
        process.execPath,
        [
          ...flags,
          `
        import { StructSDK } from './src/index.ts';
        import { observationTransport } from './src/observations/runtime/http.ts';
        import assert from 'node:assert/strict';
        const url = process.env.RECEIVER;
        const send = observationTransport(url, url);
        let intercepted = 0;
        for (const name of ['add', 'delete', 'values', Symbol.iterator]) {
          const method = Set.prototype[name];
          Set.prototype[name] = function (...args) {
            if (new Error().stack.split('\\n')[2]?.includes('network-route.ts:')) {
              intercepted++;
              throw Error('unexpected collection lookup');
            }
            return Reflect.apply(method, this, args);
          };
        }
        const sdk = new StructSDK();
        sdk.init({ endpoint: url, ingestKey: 'pk-sample', instrumentations: false });
        sdk.getTracer().startSpan('synthetic').end();
        for (const path of ['/config', '/artifact', '/batch']) {
          const request = send({ method: path === '/batch' ? 'POST' : 'GET', url: url + path,
            headers: { authorization: 'Bearer sample' }, maxBytes: 32, timeoutMs: 3000, holdProcess: true });
          if (process.env.DELIVER === 'yes') assert.equal((await request).status, 200);
          else await assert.rejects(request, {code: 'transport_error'});
        }
        await sdk.shutdown();
        assert.equal(intercepted, 0);
      `,
        ],
        {
          timeout: 16000,
          env: {
            PATH: process.env.PATH,
            NODE_EXTRA_CA_CERTS: trust,
            DELIVER: expected ? 'yes' : 'no',
            RECEIVER: `https://localhost:${port}`,
            HTTPS_PROXY: `https://user:pass@127.0.0.1:${address}`,
            OTEL_EXPORTER_OTLP_CERTIFICATE: join(dir, 'receiver.pem'),
            OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE: join(dir, 'receiver.pem'),
          },
        },
      );
    }
    const both = [upstream.cert, gateway.cert];
    await probe(both, true);
    expect(delivered.sort()).toEqual(['/artifact', '/batch', '/config', '/v1/traces']);
    expect(connections).toBeGreaterThanOrEqual(3);
    delivered.length = 0;
    const accepted = connections;
    await probe([upstream.cert], false);
    expect(connections).toBe(accepted);
    await probe([gateway.cert], false);
    expect(connections).toBeGreaterThan(accepted);
    deny = true;
    const beforeDenial = connections;
    await probe(both, false);
    expect(connections).toBeGreaterThan(beforeDenial);
    expect(delivered).toEqual([]);
    expect(errors).toEqual([]);
  } finally {
    for (const socket of peers) socket.destroy();
    for (const server of endpoints) server.close();
    rmSync(dir, { recursive: true, force: true });
  }
}, 65000);
