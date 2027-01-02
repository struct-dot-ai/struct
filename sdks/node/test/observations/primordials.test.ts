/**
 * the Observations runtime (and its capture-core bridge) reaches built-ins only through
 * `primordials.ts`. See `primordials-scan.ts` for what counts.
 */
import { spawn } from 'node:child_process';
import { mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { describe, expect, it } from 'vitest';

import { scan } from './primordials-scan.js';

const here = dirname(fileURLToPath(import.meta.url));
const pkg = join(here, '..', '..');
const runtimeDir = join(pkg, 'src', 'observations', 'runtime');
const tsconfig = join(pkg, 'tsconfig.json');

/** Every runtime file, the capture core's included, but the primordials module itself. */
function runtimeFiles(): string[] {
  return readdirSync(runtimeDir, { recursive: true, encoding: 'utf8' })
    .filter((name) => name.endsWith('.ts') && name !== 'primordials.ts')
    .map((name) => join(runtimeDir, name))
    .concat(join(pkg, 'src', 'network-route.ts'));
}

describe('primordials', () => {
  it('the runtime calls built-ins only through the primordials module', { timeout: 120_000 }, () => {
    const { findings, allowed } = scan(runtimeFiles(), tsconfig);
    // Every allowed spot names its reason; the list is printed so a review can read them.
    for (const spot of allowed) expect(spot.reason.length, `${spot.file}:${spot.line}`).toBeGreaterThan(10);
    console.log(`primordials: ${allowed.length} allowed spots\n${allowed.map((a) => `  ${a.file}:${a.line} ${a.kind}: ${a.reason}`).join('\n')}`);
    expect(findings.map((f) => `${f.file}:${f.line} ${f.kind}: ${f.text}`)).toEqual([]);
  });

  it('the check fails on each kind of direct built-in use', { timeout: 120_000 }, () => {
    const dir = mkdtempSync(join(tmpdir(), 'primordials-scan-'));
    try {
      const file = join(dir, 'probe.ts');
      writeFileSync(
        file,
        [
          'export function probe(list: number[], map: Map<string, number>, bytes: Uint8Array): unknown {',
          '  list.push(1);',
          '  for (const item of list) void item;',
          '  const copy = [...list];',
          '  const [first] = list;',
          '  list[3] = 4;',
          '  const big = map.size + bytes.length;',
          '  const later = new Map<string, number>();',
          '  return [copy, first, big, later, Math.max(1, 2), setTimeout(() => undefined, 1), bytes instanceof Uint8Array, Number.POSITIVE_INFINITY];',
          '}',
          'const Alias = WeakRef;',
          'export function aliased(value: unknown): boolean {',
          '  return value instanceof Alias;',
          '}',
          'export async function waits(pending: Promise<number>): Promise<number> {',
          '  return await pending;',
          '}',
          '// primordials: a spot the test allows, to show the marker works',
          'export const loadTime = Math.min(1, 2);',
        ].join('\n')
      );
      const { findings } = scan([file], tsconfig);
      const kinds = findings.map((f) => f.kind);
      expect(kinds).toEqual(
        expect.arrayContaining(['built-in call', 'for…of', 'spread', 'array destructuring', 'array element write', 'built-in getter', 'built-in constructor', 'instanceof a global', 'built-in static read', 'await without safe'])
      );
      expect(findings.find((f) => f.text.includes('list.push'))).toBeDefined();
      expect(findings.find((f) => f.text.includes('Math.max'))).toBeDefined();
      expect(findings.find((f) => f.text.includes('setTimeout'))).toBeDefined();
      expect(findings.find((f) => f.kind === 'built-in static read' && f.text.includes('Number.POSITIVE_INFINITY'))).toBeDefined();
      expect(findings.find((f) => f.kind === 'await without safe' && f.text.includes('await pending'))).toBeDefined();
      expect(findings.find((f) => f.kind === 'instanceof a global' && f.text.includes('instanceof Alias'))).toBeDefined();
      // Module-level code runs at load: not reported.
      expect(findings.find((f) => f.text.includes('Math.min'))).toBeUndefined();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  // The configuration client against a real local API, in a child process: the app replaces
  // `Promise[Symbol.species]`, `Promise.prototype.constructor`, or both, after the SDK loads, with a
  // constructor that counts and throws (the replaced constructor carries the same species, so a
  // `then` that consulted it would construct it).
  const modes = [
    ['species', 'keeps polling with Promise[Symbol.species] replaced after load, and nothing escapes'],
    ['constructor', 'keeps polling with Promise.prototype.constructor replaced after load, and nothing escapes'],
    ['both', 'keeps polling with both replaced after load, and nothing escapes'],
  ] as const;
  for (let i = 0; i < modes.length; i++) {
    const mode = modes[i][0];
    it(modes[i][1], { timeout: 60_000 }, async () => {
      const module = (name: string): string => JSON.stringify(pathToFileURL(join(runtimeDir, name)).href);
      const script = `
        import * as http from 'node:http';
        const { ConfigClient } = await import(${module('config-client.ts')});
        const { nodeHttp } = await import(${module('http.ts')});
        const descriptor = JSON.stringify({
          format: 'struct-config/1',
          scope: { tenantId: 't', service: 's', environment: 'e', incarnation: 'i' },
          kind: 'full',
          result: { revision: 1, artifactId: 'art_1' },
          head: { revision: 1 },
          compressedBytes: 3,
          decodedBytes: 0,
          payloadSha256: '0'.repeat(64),
          serverNow: new Date().toISOString(),
        });
        let polls = 0;
        const server = http.createServer((req, res) => {
          if (req.url.includes('/artifacts/')) return res.end('abc');
          polls++;
          if (req.headers['if-none-match']) {
            res.writeHead(304);
            return res.end();
          }
          res.writeHead(200, { etag: 'W/"one"' });
          res.end(descriptor);
        });
        await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
        const uncaught = [];
        const unhandled = [];
        process.on('uncaughtException', (error) => uncaught.push(String(error)));
        process.on('unhandledRejection', (reason) => unhandled.push(String(reason)));
        const seen = { successes: 0, failures: [], faults: 0, packages: 0 };
        const client = new ConfigClient({
          apiUrl: 'http://127.0.0.1:' + server.address().port,
          apiKey: 'sk',
          service: 's',
          environment: 'e',
          identity: {},
          send: nodeHttp,
          intervalMs: 50,
          random: () => 0.5,
          onPackage: () => (seen.packages++, null),
          onDisabled: () => undefined,
          onSuccess: () => seen.successes++,
          onFailure: (_reason, code) => seen.failures.push(code),
          onFault: () => seen.faults++,
        });
        client.start();
        while (seen.successes < 2) await new Promise((resolve) => setTimeout(resolve, 10));
        // From here the child uses callbacks only: its own awaits would meet the replacements too.
        const before = { polls, successes: seen.successes };
        let calls = 0;
        function Replaced() {
          calls++;
          throw new Error('replaced Promise constructor');
        }
        Object.defineProperty(Replaced, Symbol.species, { value: Replaced });
        const mode = ${JSON.stringify(mode)};
        if (mode !== 'constructor') Object.defineProperty(Promise, Symbol.species, { value: Replaced, configurable: true, writable: true });
        if (mode !== 'species') Promise.prototype.constructor = Replaced;
        setTimeout(() => {
          client.stop();
          server.close();
          console.log('RESULT ' + JSON.stringify({ calls, uncaught, unhandled, polls: polls - before.polls, successes: seen.successes - before.successes, failures: seen.failures, faults: seen.faults, packages: seen.packages }));
        }, 1500);
      `;
      const child = await new Promise<{ stdout: string; stderr: string; status: number | null }>((resolve) => {
        const proc = spawn(process.execPath, ['--import', 'tsx', '--unhandled-rejections=throw', '--input-type=module', '-e', script], {
          cwd: pkg,
          // tsx's shared transform cache can hand a parallel child a half-written entry.
          env: { ...process.env, TSX_DISABLE_CACHE: '1' },
        });
        let stdout = '';
        let stderr = '';
        proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
        proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
        proc.on('close', (status) => resolve({ stdout, stderr, status }));
      });
      expect(child.status, child.stderr).toBe(0);
      const line = child.stdout.split('\n').find((l) => l.startsWith('RESULT '));
      expect(line, child.stdout + child.stderr).toBeDefined();
      const result = JSON.parse(line!.slice('RESULT '.length)) as Record<string, unknown>;
      // The SDK never constructed the replacement, nothing was thrown or left unhandled, and polling
      // went on at its interval with every poll succeeding.
      expect(result).toMatchObject({ calls: 0, uncaught: [], unhandled: [], failures: [], faults: 0, packages: 1 });
      expect(result.polls as number).toBeGreaterThanOrEqual(10);
      // A poll still in flight when the client stops is counted as a request, not as a success.
      expect(result.successes as number).toBeGreaterThanOrEqual((result.polls as number) - 1);
    });
  }
});
