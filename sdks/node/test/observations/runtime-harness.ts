/**
 * Harness for the Observations runtime tests: definition records compiled by the real SIL compiler, a local fake of Struct's API and ingest, and batches decoded with the
 * codec. The compiler and the codec run through the `node_fixtures` example of
 * `struct-observation-wasm` (sdks/native/native/observation-wasm/examples).
 * The example is built here, once; it is test tooling and never part of the package.
 */
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import * as http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gunzipSync, gzipSync } from 'node:zlib';

import * as esbuild from 'esbuild';

const here = dirname(fileURLToPath(import.meta.url));
const pkg = join(here, '..', '..');
const crates = join(pkg, '..', 'native', 'native');
let helperPath: string | undefined;
/** The `node_fixtures` example, built once; its path is the one Cargo reports. */
function helper(): string {
  if (helperPath === undefined) {
    const script = join(pkg, 'scripts', 'cargo-artifact.mjs');
    const args = ['-q', '-p', 'struct-observation-wasm', '--example', 'node_fixtures', '--locked'];
    helperPath = execFileSync(process.execPath, [script, crates, 'node_fixtures', '-', '--', ...args], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'inherit'],
    }).trim();
  }
  return helperPath;
}

const work = mkdtempSync(join(tmpdir(), 'struct-observations-'));
let files = 0;

/** Removes this harness's temporary directory (compiled definitions, batches); suites call it in `afterAll`. */
export function cleanupHarness(): void {
  rmSync(work, { recursive: true, force: true });
}

/** Code for `new Worker()` that imports the runtime's sources. Bundled, since not every Node runs TypeScript in a worker. */
export async function workerCode(contents: string): Promise<{ code: string; options: { eval: true; execArgv: string[] } }> {
  const stdin = { contents, loader: 'ts' as const, resolveDir: join(pkg, 'src/observations/runtime') };
  const { outputFiles } = await esbuild.build({ stdin, bundle: true, write: false, platform: 'node', format: 'esm' });
  return { code: outputFiles[0].text, options: { eval: true, execArgv: ['--input-type=module'] } };
}

export interface DefinitionRecord {
  observation: string;
  record: { kind: 'definition'; artifact: { definition_id: string }; encodings: unknown[] };
}

/** Compiles authored definitions for Node with the real SIL compiler. */
export function compile(definitions: { observation: string; definition: unknown }[], exactNumbers = false): DefinitionRecord[] {
  const input = join(work, `definitions-${++files}.json`);
  const output = join(work, `records-${files}.json`);
  writeFileSync(input, JSON.stringify(definitions));
  execFileSync(helper(), ['compile', input, output], { stdio: ['ignore', 'ignore', 'inherit'] });
  const raw = readFileSync(output, 'utf8');
  if (!exactNumbers) return JSON.parse(raw) as DefinitionRecord[];
  return JSON.parse(raw, (_key, value, context?: { source?: string }) =>
    typeof value === 'number' && typeof context?.source === 'string' && context.source !== String(value)
      ? rawJson(context.source) : value) as DefinitionRecord[];
}

export const rawJson = (JSON as typeof JSON & { rawJSON(source: string): unknown }).rawJSON;

export interface DecodedEvent {
  event: string;
  observation: string;
  trace_id: string | null;
  span_id: string | null;
  flags: number | null;
  enclosing_span_id: string | null;
  fields: Record<string, Record<string, unknown>>;
}

export interface DecodedBatch {
  events: DecodedEvent[];
  spans: {
    trace_id: string;
    span_id: string;
    parent_span_id: string | null;
    flags: number;
    completion: string;
    status: { code: string; message: string };
    links: { trace_id: string; span_id: string; flags: number; trace_state: string; attributes: Record<string, string> }[];
    contributions: { output: string; fields: Record<string, Record<string, unknown>> }[];
    fields: Record<string, Record<string, unknown>>;
  }[];
  metrics: { metric: string; value: unknown }[];
  counters: { encoding_id: string; epoch: number; reason: string; count: number }[];
}

/** Reads one uncompressed batch back with the codec: its events. */
export function decode(batch: Uint8Array, records: DefinitionRecord[]): DecodedEvent[] {
  return decodeAll(batch, records).events;
}

/** Reads one uncompressed batch back with the codec: its events, spans and metric points. */
export function decodeAll(batch: Uint8Array, records: DefinitionRecord[]): DecodedBatch {
  const batchFile = join(work, `batch-${++files}.bin`);
  const recordsFile = join(work, `records-${files}.json`);
  writeFileSync(batchFile, batch);
  writeFileSync(recordsFile, JSON.stringify(records));
  const out = execFileSync(helper(), ['decode', batchFile, recordsFile], { encoding: 'utf8', maxBuffer: 16 << 20 });
  const decoded = JSON.parse(out) as Partial<DecodedBatch>;
  return { events: decoded.events ?? [], spans: decoded.spans ?? [], metrics: decoded.metrics ?? [], counters: decoded.counters ?? [] };
}

export interface ObservationEntry {
  id: string;
  definitions: string[];
  enabled?: boolean;
  revision?: number;
  stopSerial?: number;
  incarnation?: string;
}

/** A full `struct-config/1` package: its descriptor's fields and its gzip'd payload. */
export function configPackage(records: DefinitionRecord[], observations: ObservationEntry[]): {
  payload: Buffer;
  compressedBytes: number;
  decodedBytes: number;
  payloadSha256: string;
} {
  const lines: string[] = [];
  const seen = new Set<string>();
  // A package holds only the definitions its Observations use: anything else is refused whole.
  const used = new Set(observations.flatMap((observation) => observation.definitions));
  for (const { record } of records) {
    if (!used.has(record.artifact.definition_id) || seen.has(record.artifact.definition_id)) continue;
    seen.add(record.artifact.definition_id);
    lines.push(JSON.stringify(record));
  }
  for (const observation of observations) {
    lines.push(
      JSON.stringify({
        kind: 'observation',
        observationId: observation.id,
        incarnation: observation.incarnation ?? 'inc_1',
        stopSerial: observation.stopSerial ?? 0,
        baselineRevision: observation.revision ?? 1,
        enabled: observation.enabled ?? true,
        memberships: observation.definitions.map((definitionId) => ({
          token: `tok_${observation.id}_${definitionId.slice(-8)}`,
          retirementGeneration: 0,
          owner: { kind: 'baseline' },
          definitionId,
        })),
      })
    );
  }
  const decoded = Buffer.from(lines.join('\n'));
  const payload = gzipSync(decoded);
  return {
    payload,
    compressedBytes: payload.length,
    decodedBytes: decoded.length,
    payloadSha256: createHash('sha256').update(payload).digest('hex'),
  };
}

export const SERVICE = 'planner';
export const ENVIRONMENT = 'test';

export interface FakeApi {
  url: string;
  /** Every request's method, path, headers and body as received. */
  requests: { method: string; path: string; headers: http.IncomingHttpHeaders; body: Buffer }[];
  /** Each delivered batch, gunzip'd. */
  batches: Uint8Array[];
  /** Sets the configuration served from now on. */
  serve(records: DefinitionRecord[], observations: ObservationEntry[]): void;
  /** Serves the client policy's withdrawal from now on. */
  disable(code?: string): void;
  /** Makes the config route fail with this status from now on (null: answer normally). */
  failWith(status: number | null): void;
  /** Answers configuration without an ETag from now on, as a proxy that strips it (never a 304). */
  stripEtag(on: boolean): void;
  /**
   * Breaks the next configuration answers until `fault(null)`: a descriptor for another scope,
   * an artifact whose bytes don't match its hash or are short, a descriptor over 64 KiB, or a
   * request that never gets an answer. `damaged` and `short` serve them as a new artifact.
   */
  fault(kind: 'wrong_scope' | 'damaged' | 'short' | 'oversized' | 'stall' | 'decoded_size' | 'stall_artifact' | null): void;
  /**
   * Requests the fake still holds open, unanswered, on a live connection (a stalled request's).
   * Idle keep-alive connections, which Node's global agent keeps by default, don't count.
   */
  openConnections(): Promise<number>;
  close(): Promise<void>;
}

/** A local fake of the config routes and the batch ingest route. */
export async function fakeApi(): Promise<FakeApi> {
  const requests: FakeApi['requests'] = [];
  const batches: Uint8Array[] = [];
  let revision = 0;
  let artifactId = '';
  let current: ReturnType<typeof configPackage> | undefined;
  let disabled: string | undefined;
  let failure: number | null = null;
  let noEtag = false;
  let fault: 'wrong_scope' | 'damaged' | 'short' | 'oversized' | 'stall' | 'decoded_size' | 'stall_artifact' | null = null;
  const unanswered = new Set<http.ServerResponse>();
  const server = http.createServer((req, res) => {
    unanswered.add(res);
    res.on('close', () => unanswered.delete(res));
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => {
      const url = new URL(req.url ?? '/', 'http://localhost');
      requests.push({ method: req.method ?? '', path: url.pathname, headers: req.headers, body: Buffer.concat(chunks) });
      if (req.method === 'POST' && url.pathname === '/v1/observations/batches') {
        batches.push(new Uint8Array(gunzipSync(Buffer.concat(chunks))));
        res.writeHead(202).end();
        return;
      }
      if (url.searchParams.get('service') !== SERVICE || url.searchParams.get('environment') !== ENVIRONMENT) {
        res.writeHead(400).end();
        return;
      }
      if (url.pathname === '/api/observations/runtime/config') {
        if (fault === 'stall') return; // Never answered: the client's deadline ends it.
        if (fault === 'oversized') {
          res.writeHead(200, { 'content-type': 'application/json' }).end(' '.repeat(70 * 1024));
          return;
        }
        if (failure !== null) {
          res.writeHead(failure, { 'content-type': 'application/json' }).end('{"detail":{"code":"configuration_unavailable"}}');
          return;
        }
        const scope = { tenantId: 't_1', service: SERVICE, environment: ENVIRONMENT };
        const body = disabled
          ? { format: 'struct-config/1', scope, kind: 'disabled', reason: { code: disabled, message: 'blocked' }, serverNow: new Date().toISOString() }
          : {
              format: 'struct-config/1',
              scope: { ...scope, incarnation: 'inc_1' },
              kind: 'full',
              result: { revision, artifactId },
              head: { revision },
              compressedBytes: current?.compressedBytes ?? 0,
              decodedBytes: current?.decodedBytes ?? 0,
              payloadSha256: current?.payloadSha256 ?? '',
              serverNow: new Date().toISOString(),
            };
        if (fault === 'wrong_scope') (body.scope as { service: string }).service = 'someone-else';
        if (fault === 'decoded_size') (body as { decodedBytes: number }).decodedBytes += 1;
        const etag = `W/"${disabled ? `disabled-${disabled}` : artifactId}"`;
        const base = req.headers['x-struct-base-artifact'];
        const held = disabled ? undefined : artifactId;
        if (req.headers['if-none-match'] === etag && base === held && fault === null) {
          res.writeHead(304, { etag }).end();
          return;
        }
        res.writeHead(200, noEtag ? { 'content-type': 'application/json' } : { 'content-type': 'application/json', etag }).end(JSON.stringify(body));
        return;
      }
      if (url.pathname === `/api/observations/runtime/artifacts/${artifactId}` && current && fault === 'stall_artifact') {
        // Part of the body, then nothing: the download stays open until the client gives up.
        res.writeHead(200, { 'content-type': 'application/gzip' });
        res.write(current.payload.subarray(0, Math.max(1, current.payload.length >> 1)));
        return;
      }
      if (url.pathname === `/api/observations/runtime/artifacts/${artifactId}` && current && fault === 'damaged') {
        const damaged = Buffer.from(current.payload);
        damaged[damaged.length - 1] ^= 0xff;
        res.writeHead(200, { 'content-type': 'application/gzip' }).end(damaged);
        return;
      }
      if (url.pathname === `/api/observations/runtime/artifacts/${artifactId}` && current && fault === 'short') {
        res.writeHead(200, { 'content-type': 'application/gzip' }).end(current.payload.subarray(0, current.payload.length - 1));
        return;
      }
      if (url.pathname === `/api/observations/runtime/artifacts/${artifactId}` && current) {
        res.writeHead(200, { 'content-type': 'application/gzip' }).end(current.payload);
        return;
      }
      res.writeHead(404).end();
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address() as { port: number };
  const api: FakeApi = {
    url: `http://127.0.0.1:${address.port}`,
    requests,
    batches,
    serve(records, observations) {
      current = configPackage(records, observations);
      revision++;
      artifactId = `art_${revision}`;
      disabled = undefined;
    },
    disable(code = 'client_not_approved') {
      disabled = code;
    },
    fault(kind) {
      fault = kind;
    },
    openConnections: () =>
      new Promise<number>((resolve) =>
        setImmediate(() => resolve([...unanswered].filter((res) => !res.writableEnded && !res.socket?.destroyed).length))
      ),
    failWith(status) {
      failure = status;
    },
    stripEtag(on) {
      noEtag = on;
    },
    close: () =>
      new Promise<void>((resolve) => {
        server.closeAllConnections?.();
        server.close(() => resolve());
      }),
  };
  api.serve([], []);
  return api;
}

/** Health records the runtime emitted through Struct's logger. */
export interface EmittedHealth {
  key: string;
  reason: string;
  code: string;
  observationId: string;
  streamId: string;
}

export function healthLogger(): { logger: { emit(record: { attributes?: Record<string, unknown> }): void }; records: EmittedHealth[] } {
  const records: EmittedHealth[] = [];
  return {
    records,
    logger: {
      emit(record) {
        const a = record.attributes ?? {};
        records.push({
          key: String(a['struct.observations.condition_key']),
          reason: String(a['struct.observations.reason']),
          code: String(a['struct.observations.code']),
          observationId: String(a['struct.observations.observation_id']),
          streamId: String(a['struct.observations.stream_id']),
        });
      },
    },
  };
}

/** Controllable clocks for freshness. */
export function manualClocks(): { wall: number; monotonic: number; clocks: { wall(): number; monotonic(): number } } {
  const state = {
    wall: 1_800_000_000_000,
    monotonic: 1_000,
    clocks: {
      wall: () => state.wall,
      monotonic: () => state.monotonic,
    },
  };
  return state;
}
