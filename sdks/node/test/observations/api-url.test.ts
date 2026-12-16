import { expect, test } from 'vitest';
import { resolveApiUrl } from '../../src/observations/runtime/index.js';

test("Struct's own ingest polls Struct's observability API", () => {
  expect(resolveApiUrl(undefined, 'https://ingest.struct.ai', {})).toBe('https://obs-api.struct.ai');
  expect(resolveApiUrl(undefined, 'https://ingest.struct.ai:443/v1', {})).toBe('https://obs-api.struct.ai');
});

test('an explicit API URL wins, then STRUCT_API_URL, and both trim trailing slashes', () => {
  const env = { STRUCT_API_URL: 'https://api.struct.ai/' };
  expect(resolveApiUrl('https://arg.example.com/', 'https://ingest.struct.ai', env)).toBe('https://arg.example.com');
  expect(resolveApiUrl(undefined, 'https://ingest.struct.ai', env)).toBe('https://api.struct.ai');
});

test('a custom ingest endpoint has no guessed API', () => {
  expect(resolveApiUrl(undefined, 'https://collector.acme.internal', {})).toBeUndefined();
  expect(resolveApiUrl(undefined, 'https://ingest.struct.ai.evil.example', {})).toBeUndefined();
});
