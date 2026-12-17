import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { checkNode } from '../dist/observations/check-node.js';

// These are complete SIL definitions so the exact cases can also run against a live SDK.
function fixtures() {
  const path = "args['marker']";
  const literal = { literal: "args['ghost']" };
  const present = { present: { path } };
  const isNull = { is_null: { path } };
  const capture = (read) => ({ label: { read, type: 'string' } });
  const at = { event: 'enter' };
  const event = (name) => ({ event: { name } });
  const pair = (name) => ({
    start: { at },
    end: { events: ['return', 'unwind'] },
    emit: { span: { kind: 'internal', parent: 'current', name } },
  });
  return {
    conditional: {
      at,
      capture: capture({
        if: { present: { path: "args['fallback']" } },
        then: literal,
        else: { if: { is_null: { path: "args['fallback']" } }, then: path, else: literal },
      }),
      emit: event('nested'),
    },
    predicate: {
      at,
      when: {
        and: [present, { not: { or: [{ present: { path: "args['fallback']" } }, isNull] } }],
      },
      emit: event('predicate'),
    },
    metric: {
      at,
      emit: { metrics: [{ type: 'counter', name: 'metric', unit: '1', value: 1, when: isNull }] },
    },
    start: { ...pair('start'), start: { at, capture: capture(path) } },
    finish: {
      ...pair('finish'),
      on: [{ at: { event: 'return' }, capture: capture(path), emit: event('returned') }],
    },
    literal: { at, capture: capture(literal), emit: event('literal') },
    pair: pair('pair'),
  };
}

test('Node matches arguments in branches, predicates, metrics and both phases, ignoring literals', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'node-binding-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(join(root, 'package.json'), JSON.stringify({ name: 'checkout-demo' }));
  const candidates = Object.entries(fixtures()).map(([id, body]) => ({
    moduleId: 'checkout-demo/cart.mjs',
    observationId: id,
    definitionId: id,
    runtime: 'node',
    source: JSON.stringify({
      target: { module: 'checkout-demo/cart.mjs', symbol: 'checkout_' + id },
      ...body,
    }),
  }));
  for (const param of ['marker', 'renamed']) {
    writeFileSync(
      join(root, 'cart.mjs'),
      Object.keys(fixtures())
        .map((id) => `export function checkout_${id}(${param}, fallback) {}`)
        .join('\n')
    );
    const results = await checkNode(root, candidates);
    for (const [i, result] of results.entries()) {
      const id = candidates[i].observationId;
      const missing = param === 'renamed' && !['literal', 'pair'].includes(id);
      assert.equal(result.reason, missing ? 'parameter_not_found' : 'selected', id);
      assert.equal(result.status, missing ? 'incompatible' : 'compatible', id);
    }
  }
});
