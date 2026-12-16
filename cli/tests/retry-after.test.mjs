import assert from 'node:assert/strict';
import { test } from 'node:test';
import { retryAfterSeconds } from '../dist/api/retry-after.js';

test('Retry-After accepts safe delay-seconds and preserves existing API parsing', () => {
  for (const raw of ['0', '003', '86400']) {
    assert.equal(retryAfterSeconds(raw), Number(raw));
    assert.equal(retryAfterSeconds(raw, { legacyNumeric: true }), Number(raw));
  }
  for (const raw of [undefined, 'Mon, 14 Dec 2026 10:30:00 GMT', '-1', '1.5']) {
    assert.equal(retryAfterSeconds(raw), undefined);
    assert.equal(retryAfterSeconds(raw, { legacyNumeric: true }), undefined);
  }
  for (const raw of ['', '1.0', '1e3', '9007199254740992']) {
    assert.equal(retryAfterSeconds(raw), undefined);
    assert.equal(retryAfterSeconds(raw, { legacyNumeric: true }), Number(raw));
  }
  assert.equal(retryAfterSeconds('3', { fallback: 9 }), 3);
  assert.equal(retryAfterSeconds('bad', { fallback: 9 }), 9);
  assert.equal(retryAfterSeconds(undefined, { fallback: -1 }), undefined);
  assert.equal(retryAfterSeconds('9007199254740992', { fallback: 9 }), undefined);
});
