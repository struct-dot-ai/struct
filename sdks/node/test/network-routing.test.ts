import { createServer, get as httpGet, globalAgent } from 'node:http';
import { get } from 'node:https';
import { createServer as createTcpServer, type AddressInfo } from 'node:net';
import type { Duplex } from 'node:stream';
import { LoggerProvider } from '@opentelemetry/sdk-logs';
import { MeterProvider } from '@opentelemetry/sdk-metrics';
import { BasicTracerProvider } from '@opentelemetry/sdk-trace-base';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import {
  StructSDK,
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from '../src/index.js';
import { routeTo, selectGateway } from '../src/network-route.js';
import { setFlushTimeoutForTests } from '../src/otel-factories.js';
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from './helpers/otlp-sink.js';

let collector: OtlpSink;
let gateway: OtlpSink;

beforeEach(async () => {
  collector = await OtlpSink.start();
  gateway = await OtlpSink.start();
  for (const key of ['http_proxy', 'https_proxy', 'all_proxy', 'no_proxy']) {
    vi.stubEnv(key, undefined);
    vi.stubEnv(key.toUpperCase(), undefined);
  }
});

afterEach(async () => {
  vi.unstubAllEnvs();
  await Promise.all([collector.close(), gateway.close()]);
});

function instrument() {
  const destination = { ingestKey: 'pk-sample', endpoint: collector.endpoint };
  const sdk = new StructSDK();
  sdk.init({ ...destination, instrumentations: false });
  const meters = new MeterProvider({ readers: [structMetricReader(destination)] });
  return async () => {
    sdk.getLogger().emit({ body: 'parcel dispatched' });
    sdk.getTracer().startSpan('dispatch').end();
    meters.getMeter('warehouse').createCounter('parcels').add(8);
    await Promise.all([meters.shutdown(), sdk.shutdown()]);
  };
}

it('selects a private route at construction and forwards each signal with origin and proxy headers', async () => {
  const original = globalAgent;
  vi.stubEnv('HTTP_PROXY', collector.endpoint);
  vi.stubEnv('http_proxy', gateway.endpoint.replace('http://', 'http://a%40b:x%3Ay@'));
  const send = instrument();
  vi.stubEnv('no_proxy', '*');
  await send();
  expect(globalAgent).toBe(original);
  expect(collector.requests).toHaveLength(0);
  expect(gateway.requests).toHaveLength(3);
  for (const { headers } of gateway.requests) {
    expect(headers.host).toBe(new URL(collector.endpoint).host);
    expect(headers['x-struct-ingest-key']).toBe('pk-sample');
    expect(headers['proxy-authorization']).toBe(`Basic ${Buffer.from('a@b:x:y').toString('base64')}`);
  }
  const payload = (signal: string) => gateway.to(`${collector.endpoint}/v1/${signal}`)[0].body;
  expect(itemsOf(decodeTraces(payload('traces')))[0].name).toBe('dispatch');
  expect(itemsOf(decodeLogs(payload('logs')))[0].body).toBe('parcel dispatched');
  expect(itemsOf(decodeMetrics(payload('metrics')))[0].values).toEqual([8]);
});

it.each(['ftp://localhost', 'invalid', 'http://bad:%XY@localhost'])(
  'never sends directly for an unusable proxy setting %s',
  async (value) => {
    vi.stubEnv('ALL_PROXY', value);
    await instrument()();
    expect(collector.requests).toHaveLength(0);
  },
);

it('evaluates the Observation API separately from the exempt ingest port', async () => {
  vi.stubEnv('all_proxy', gateway.endpoint);
  vi.stubEnv('NO_PROXY', new URL(collector.endpoint).host);
  const instance = new StructSDK();
  instance.init({
    endpoint: collector.endpoint,
    apiUrl: 'http://127.0.0.1:1',
    serviceName: 'warehouse',
    environment: 'local',
    ingestKey: 'sk-v1.synthetic.test',
    instrumentations: false,
  });
  try {
    instance.getTracer().startSpan('request').end();
    await instance.flush();
    await gateway.waitFor('http://127.0.0.1:1/api/observations/runtime/config', 1, 3500);
    expect(collector.to('/v1/traces')).toHaveLength(1);
    expect(gateway.requests[0].headers.authorization).toBe('Bearer sk-v1.synthetic.test');
  } finally {
    await instance.shutdown();
  }
});

it('prefers the matching scheme and lowercase variables before falling back to all_proxy', () => {
  const env = {
    HTTPS_PROXY: 'http://first.test',
    https_proxy: 'https://secure.test:3128',
    ALL_PROXY: 'https://second.test',
    all_proxy: 'http://either.test',
  };
  const secure = new URL('https://telemetry.test');
  expect(selectGateway(secure, env)).toMatchObject({ host: 'secure.test', port: 3128, encrypted: true });
  expect(selectGateway(new URL(collector.endpoint), env)).toMatchObject({ host: 'either.test', port: 80 });
  expect(selectGateway(secure, { HTTP_PROXY: gateway.endpoint })).toBeUndefined();
  expect(selectGateway(secure, { ...env, no_proxy: 'other.test', NO_PROXY: '*' })).toBeDefined();
});

it.each([
  ['store.test', '*', true],
  ['store.test', 'STORE.TEST.:443', true],
  ['store.test:9443', 'store.test:443', false],
  ['a.store.test', 'store.test', false],
  ['a.store.test', 'local, .store.test', true],
  ['notstore.test', '*.store.test', false],
  ['b.store.test', '*.store.test:443', true],
  ['store.test', '0.0.0.0/0', false],
  ['192.0.2.70', '192.0.2.64/26', true],
  ['192.0.2.60', '192.0.2.64/26', false],
  ['192.0.2.3', '192.0.2.1-192.0.2.3', true],
  ['192.0.2.4', '192.0.2.1-192.0.2.3', false],
  ['192.0.2.4', '192.0.2.4/33', false],
  ['[::1]', '::1', true],
  ['[::1]:9000', '[::1]:9000', true],
  ['[::1]', '[::1]:80', false],
  ['[2001:db8::8]', '2001:db8::/48', true],
  ['[2001:db8::8]', '2001:db8::7-2001:db8::9', true],
] as const)('checks %s against NO_PROXY=%s without resolving hostnames', (authority, rule, direct) => {
  const route = selectGateway(new URL(`https://${authority}`), {
    HTTPS_PROXY: gateway.endpoint,
    NO_PROXY: rule,
  });
  expect(route === undefined).toBe(direct);
});

it.each(['direct TLS', 'CONNECT', 'tunneled TLS'])(
  'cancels private span and log connections stalled in %s at the SDK deadline',
  async (stage) => {
    const pending = new Set<Duplex>();
    let attempts = 0;
    const stall = (peer: Duplex) => {
      attempts++;
      peer
        .on('close', () => pending.delete(peer))
        .on('end', () => peer.end())
        .resume();
      if (stage === 'CONNECT') pending.add(peer);
      else {
        peer.once('data', () => pending.add(peer));
        if (stage === 'tunneled TLS') peer.write('HTTP/1.1 200 OK\r\n\r\n');
      }
    };
    const direct = stage === 'direct TLS';
    const server = direct ? createTcpServer(stall) : createServer().on('connect', (_, peer) => stall(peer));
    await new Promise<void>((ready) => server.listen(0, '127.0.0.1', ready));
    const host = `127.0.0.1:${(server.address() as AddressInfo).port}`;
    if (!direct) vi.stubEnv('HTTPS_PROXY', `http://${host}`);
    const sdk = new StructSDK();
    sdk.init({
      endpoint: direct ? `https://${host}` : 'https://ingest.test',
      ingestKey: 'pk-sample',
      instrumentations: false,
    });
    try {
      sdk.getTracer().startSpan('dispatch').end();
      sdk.getLogger().emit({ body: 'sent' });
      const flush = sdk.flush(5000);
      await vi.waitFor(() => expect(pending.size).toBe(2), { timeout: 2000 });
      await sdk.shutdown(150);
      await vi.waitFor(() => expect(pending.size).toBe(0));
      await flush;
      expect(attempts).toBe(2);
    } finally {
      for (const peer of pending) peer.destroy();
      server.close();
    }
  },
  8000,
);

it('cancels private retry waits but does not cancel an ordinary flush at its deadline', async () => {
  collector.setThen('503:1');
  const sdk = new StructSDK();
  sdk.init({ endpoint: collector.endpoint, ingestKey: 'pk-sample', instrumentations: false });
  sdk.getTracer().startSpan('dispatch').end();
  sdk.getLogger().emit({ body: 'sent' });
  await sdk.flush(50);
  await Promise.all([collector.waitFor('/v1/logs', 2), collector.waitFor('/v1/traces', 2)]);
  // An answer during the shutdown would keep the retries going, so these arrive before it.
  await new Promise((resolve) => setTimeout(resolve, 50));
  await sdk.shutdown(100);
  collector.setThen('ok');
  await new Promise((resolve) => setTimeout(resolve, 1400));
  expect(collector.requests).toHaveLength(4);
}, 8000);

it('drains private logs before spans when the receiver responds in time', async () => {
  const sdk = new StructSDK();
  sdk.init({ endpoint: collector.endpoint, ingestKey: 'pk-sample', instrumentations: false });
  sdk.getTracer().startSpan('dispatch').end();
  sdk.getLogger().emit({ body: 'sent' });
  await sdk.shutdown();
  expect(collector.requests.map((request) => request.path)).toEqual(['/v1/logs', '/v1/traces']);
});

it.each(['CONNECT', 'TLS'])(
  'closes pending %s sockets at factory shutdown without closing the host agent',
  async (stage) => {
    const peers = new Set<Duplex>();
    const handshakes: string[] = [];
    const proxy = createServer((_, res) => res.end('ok'));
    proxy.on('connect', (req, peer) => {
      peers.add(peer);
      peer
        .on('close', () => peers.delete(peer))
        .on('end', () => peer.end())
        .resume();
      if (stage === 'CONNECT') handshakes.push(req.url!);
      else {
        peer.once('data', () => handshakes.push(req.url!));
        peer.write('HTTP/1.1 200 OK\r\n\r\n');
      }
    });
    await new Promise<void>((ready) => proxy.listen(0, '127.0.0.1', ready));
    const address = `http://127.0.0.1:${(proxy.address() as AddressInfo).port}`;
    vi.stubEnv('HTTPS_PROXY', address);
    const original = globalAgent;
    setFlushTimeoutForTests(250);
    try {
      for (let i = 0; i < 2; i++) {
        const opts = { ingestKey: 'sk-v1.synthetic.test', endpoint: 'https://ingest.test' };
        const spans = structSpanProcessor(opts);
        const logs = structLogRecordProcessor(opts);
        const reader = structMetricReader(opts);
        const tracerProvider = new BasicTracerProvider({ spanProcessors: [spans] });
        const loggerProvider = new LoggerProvider({ processors: [logs] });
        const meterProvider = new MeterProvider({ readers: [reader] });
        const sdk = new StructSDK();
        sdk.init({
          ...opts,
          serviceName: 'warehouse',
          environment: 'local',
          apiUrl: 'https://api.test',
          instrumentations: false,
          tracerProvider,
          loggerProvider,
          meterProvider,
        });
        sdk.getTracer().startSpan('shipment').end();
        sdk.getLogger().emit({ body: 'sent' });
        meterProvider.getMeter('app').createCounter('orders').add(1);
        const flushed = Promise.all([spans.forceFlush(), logs.forceFlush(), reader.forceFlush()]);
        try {
          await vi.waitFor(() => expect(handshakes).toHaveLength(4), { timeout: 2000 });
          expect(handshakes.filter((host) => host === 'api.test:443')).toHaveLength(1);
        } finally {
          await Promise.all([
            sdk.shutdown(250),
            spans.shutdown(),
            logs.shutdown(),
            reader.shutdown(),
            flushed,
          ]);
        }
        await vi.waitFor(() => expect(peers.size).toBe(0));
        expect(handshakes.splice(0)).toHaveLength(4);
        expect(globalAgent).toBe(original);
        await new Promise<void>((resolve, reject) => {
          httpGet(address, (response) => response.on('end', resolve).resume()).on('error', reject);
        });
      }
    } finally {
      setFlushTimeoutForTests();
      for (const peer of peers) peer.destroy();
      proxy.closeAllConnections();
      proxy.close();
    }
  },
  10000,
);

it.each(['CONNECT', 'TLS'])(
  'keeps the request inactivity timeout during %s',
  async (phase) => {
    const proxy = createServer();
    proxy.on('connect', (_, stream) => {
      stream.resume();
      stream.on('end', () => stream.end());
      if (phase === 'TLS') stream.write('HTTP/1.1 200 OK\r\n\r\n');
    });
    await new Promise<void>((ready) => proxy.listen(0, '127.0.0.1', ready));
    const endpoint = new URL('https://ingest.test');
    const agent = routeTo(endpoint, {
      HTTPS_PROXY: `http://127.0.0.1:${(proxy.address() as AddressInfo).port}`,
    })();
    try {
      const failure = await new Promise<Error>((resolve) =>
        get(endpoint, { agent }).on('error', resolve).setTimeout(120),
      );
      expect(failure).toMatchObject({ code: 'ETIMEDOUT' });
    } finally {
      agent.destroy();
      proxy.close();
    }
  },
  3000,
);
