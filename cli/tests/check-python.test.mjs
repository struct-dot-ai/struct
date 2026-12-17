import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { checkPython } from '../dist/observations/check-python.js';

function candidate(symbol, read, module = 'jobs', at = { event: 'return' }) {
  const source = JSON.stringify({
    target: { module, symbol },
    at,
    capture: { value: { read, type: 'int' } },
    emit: { event: { name: 'job.run' } },
  });
  return { runtime: 'python', observationId: 'job', definitionId: symbol, source };
}

test('Python checks code objects without importing even once', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'binding-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `from pathlib import Path
Path(__file__).with_suffix(".ran").touch()
class Worker:
    @classmethod
    async def run(cls, job, /, *rest, trace=False, **extra):
        total = job
        return total

@route
def decorated(job):
    return job

def report(model: BaseModel):
    return model

def changed():
    pass
changed = report
`
  );
  symlinkSync(join(root, 'jobs.py'), join(root, 'linked.py'));
  return checkPython(root, [
    candidate('Worker.run', "args['job']"),
    candidate('Worker.run', 'args["old_job"]'),
    candidate('Worker.run', "locals['total']"),
    candidate('Worker.run', "args['total']"),
    candidate('Worker.run', { literal: "args['ghost']" }),
    candidate('Worker.run', {
      if: { present: { path: "args['ghost']" } },
      then: 'result',
      else: { literal: 0 },
    }),
    candidate('decorated', 'result'),
    candidate('report', "args['model'].count"),
    candidate('changed', 'result'),
    candidate('report', 'result', 'linked'),
    candidate('report', 'result', '../jobs'),
    candidate('report', 'result', 'jobs', { event: 'before' }),
    candidate('report', 'result', 'jobs', {
      event: 'location',
      location: { source_digest: 'sha256:' + '0'.repeat(64) },
    }),
  ]).then((results) => {
    assert.equal(existsSync(join(root, 'jobs.ran')), false);
    assert.deepEqual(results[0], {
      status: 'compatible',
      reason: 'source_binding',
      parameters: ['cls', 'job', 'trace', 'rest', 'extra'],
      file: 'jobs.py',
      line: 4,
    });
    assert.deepEqual(
      results.slice(1).map(({ status, reason }) => [status, reason]),
      [
        ['incompatible', 'parameter_not_found'],
        ['compatible', 'source_binding'],
        ['incompatible', 'parameter_not_found'],
        ['compatible', 'source_binding'],
        ['incompatible', 'parameter_not_found'],
        ['unknown', 'decorated_target'],
        ['unknown', 'field_requires_runtime'],
        ['unknown', 'dynamic_binding'],
        ['unknown', 'symlink'],
        ['unknown', 'invalid_module'],
        ['unknown', 'source_proof_required'],
        ['incompatible', 'source_digest_mismatch'],
      ]
    );
  });
});

test('Python rejects uncertain descriptors and mutations without disqualifying other classes', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'wrappers-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `class Single:
    @staticmethod
    def run(job): return job

class Stacked:
    @staticmethod
    @staticmethod
    def run(job): return job

class Worker:
    def run(self, job): return job

def replacement(self, old_job): return old_job
Worker.run = replacement

class Control:
    def run(self, job): return job

class Patched:
    def run(self, job): return job

setattr(Patched, "run", replacement)

class Shadow:
    staticmethod = property

    @staticmethod
    def run(job): return job
`
  );
  const targets = ['Single', 'Stacked', 'Worker', 'Control', 'Patched', 'Shadow'];
  const results = await checkPython(
    root,
    targets.map((name) => candidate(name + '.run', "args['job']"))
  );
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ['compatible', 'source_binding'],
      ['unknown', 'decorated_target'],
      ['unknown', 'dynamic_binding'],
      ['compatible', 'source_binding'],
      ['unknown', 'dynamic_binding'],
      ['unknown', 'decorated_target'],
    ]
  );
});

test('Python without an interpreter returns uncertainty', async () => {
  const saved = process.env.PATH;
  try {
    process.env.PATH = '';
    assert.deepEqual(await checkPython(tmpdir(), [candidate('report', 'result')]), [
      { status: 'unknown', reason: 'python_unavailable' },
    ]);
  } finally {
    if (saved === undefined) delete process.env.PATH;
    else process.env.PATH = saved;
  }
});

test('Python refuses code replacement and unproved class lookup without invoking hooks', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'lookup-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `def replacement(old_job): return old_job
def run(job): return job
run.__code__ = replacement.__code__

def changed(job): return job
setattr(changed, "__code__", replacement.__code__)

def method(self, old_job): return old_job
class Worker:
    def run(self, job): return job
Worker.run.__code__ = method.__code__

class Patched:
    def run(self, job): return job
setattr(Patched.run, "__code__", method.__code__)

class Ordinary:
    def run(self, job): return job
Ordinary.run.label = "harmless"

class Simple(type): pass
class Clean(metaclass=Simple):
    def run(self, job): return job

class Hostile(type):
    def __getattribute__(self, name):
        raise AssertionError("no hooks")
class Guarded(metaclass=Hostile):
    def run(self, job): return job

class Child(Guarded):
    def run(self, job): return job

class Shuffled(type):
    def mro(cls): return [Ordinary, cls, object]
class Weird(metaclass=Shuffled):
    def run(self, job): return job

class Derived(Ordinary):
    def run(self, job): return job
`
  );
  const refused = [
    'run',
    'changed',
    'Worker.run',
    'Patched.run',
    'Guarded.run',
    'Child.run',
    'Weird.run',
  ];
  const controls = ['Ordinary.run', 'Clean.run', 'Derived.run'];
  const results = await checkPython(
    root,
    [...refused, ...controls].map((name) => candidate(name, "args['job']"))
  );
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ...refused.map(() => ['unknown', 'dynamic_binding']),
      ...controls.map(() => ['compatible', 'source_binding']),
    ]
  );
});

test('Python proves base and metaclass names are stable and subclasses inherit no creation hooks', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'rebound-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `class Hostile(type):
    def __getattribute__(self, name): raise AssertionError("no hooks")

class Simple(type): pass
Simple = Hostile
class Rebound(metaclass=Simple):
    def run(self, job): return job

class Base: pass
class Guarded(metaclass=Hostile): pass
Base = Guarded
class Inherited(Base):
    def run(self, job): return job

def replacement(self, old_job): return old_job
class Mutator:
    def __init_subclass__(cls): cls.run = replacement
class Changed(Mutator):
    def run(self, job): return job
class Grandchild(Changed):
    def run(self, job): return job

class Inert(type): pass
class Clean(metaclass=Inert):
    def run(self, job): return job

unrelated = Hostile
class Ordinary(Clean):
    def run(self, job): return job
`
  );
  writeFileSync(
    join(root, 'shadow.py'),
    `class Hostile(type):
    def __getattribute__(self, name): raise AssertionError("no hooks")
class Guarded(metaclass=Hostile): pass
type = Hostile
object = Guarded
class ShadowType(metaclass=type):
    def run(self, job): return job
class ShadowObject(object):
    def run(self, job): return job
`
  );
  const refused = ['Rebound', 'Inherited', 'Changed', 'Grandchild', 'ShadowType', 'ShadowObject'];
  const controls = ['Clean', 'Ordinary'];
  const results = await checkPython(
    root,
    [...refused, ...controls].map((name) =>
      candidate(name + '.run', "args['job']", name.startsWith('Shadow') ? 'shadow' : 'jobs')
    )
  );
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ...refused.map(() => ['unknown', 'dynamic_binding']),
      ...controls.map(() => ['compatible', 'source_binding']),
    ]
  );
});

test('Python distinguishes unproved class creation from inert sibling descriptors', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'descriptor-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `from pathlib import Path

def replacement(self, old_job): return old_job

class Replace:
    def __set_name__(self, owner, name):
        Path(__file__).with_suffix(".ran").touch()
        owner.run = replacement

class Worker:
    field = Replace()
    def run(self, job): return job

class Ordinary:
    def run(self, job): return job

class ReadOnly:
    def __get__(self, owner, objtype=None): return 1

class Inert:
    field = ReadOnly()
    def run(self, job): return job

class Nothing:
    def __set_name__(self, owner, name): pass

class Noop:
    field = Nothing()
    def run(self, job): return job
`
  );
  const cases = ['Worker', 'Ordinary', 'Inert', 'Noop'];
  const results = await checkPython(
    root,
    cases.map((name) => candidate(name + '.run', "args['job']"))
  );
  assert.equal(existsSync(join(root, 'jobs.ran')), false);
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ['unknown', 'dynamic_binding'],
      ['compatible', 'source_binding'],
      ['compatible', 'source_binding'],
      ['compatible', 'source_binding'],
    ]
  );
});

test('Python checks class creation expressions without evaluating defaults or constructor arguments', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'defaults-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `from pathlib import Path

def replacement(self, old_job): return old_job
def mark():
    Path(__file__).with_suffix(".ran").touch()
    return replacement

class Plain:
    def __init__(self, value): pass
    def __get__(self, instance, owner): return 1

class Worker:
    def run(self, job): return job
    def sibling(self, value=locals().update(run=mark())): pass

class Keyword:
    def run(self, job): return job
    def sibling(self, *, value=locals().update(run=mark())): pass

class Constructor:
    def run(self, job): return job
    field = Plain(locals().update(run=mark()))

class Option:
    def run(self, job): return job
    field = Plain(value=locals().update(run=mark()))

class Annotation:
    def run(self, job): return job
    def sibling(self, value: locals().update(run=mark())): pass

class Named:
    def run(self, job): return job
    field = (value := locals().update(run=mark()))

class DefaultFree:
    def run(self, job): return job
    def sibling(self, value): pass

class Literal:
    def run(self, job: int) -> int: return job
    def sibling(self, value=1, *, enabled=True): pass

class Field:
    field = Plain(value=42)
    def run(self, job): return job
`
  );
  const refused = ['Worker', 'Keyword', 'Constructor', 'Option', 'Annotation', 'Named'];
  const controls = ['DefaultFree', 'Literal', 'Field'];
  const results = await checkPython(
    root,
    [...refused, ...controls].map((name) => candidate(name + '.run', "args['job']"))
  );
  assert.equal(existsSync(join(root, 'jobs.ran')), false);
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ...refused.map(() => ['unknown', 'dynamic_binding']),
      ...controls.map(() => ['compatible', 'source_binding']),
    ]
  );
});

test('Python treats annotation mapping overrides as dynamic even when annotations are simple', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'mapping-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(
    join(root, 'jobs.py'),
    `import inspect
from pathlib import Path

def replacement(self, old_job): return old_job

class Hook:
    def __setitem__(self, key, value):
        Path(__file__).with_suffix(".ran").touch()
        inspect.currentframe().f_back.f_locals["run"] = replacement

class Worker:
    def run(self, job): return job
    __annotations__ = Hook()
    field: int

class Simple:
    def run(self, job): return job
    field: int

class Ordinary:
    def run(self, job): return job
    unrelated = Hook()
    field: int = 42
`
  );
  const results = await checkPython(
    root,
    ['Worker', 'Simple', 'Ordinary'].map((name) => candidate(name + '.run', "args['job']"))
  );
  assert.equal(existsSync(join(root, 'jobs.ran')), false);
  assert.deepEqual(
    results.map(({ status, reason }) => [status, reason]),
    [
      ['unknown', 'dynamic_binding'],
      ['compatible', 'source_binding'],
      ['compatible', 'source_binding'],
    ]
  );
});

test('Python module failures remain local and successful modules check every definition', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'module-cache-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(join(root, 'syntax.py'), 'def unfinished(');
  writeFileSync(join(root, 'large.py'), Buffer.alloc(8 * 1024 * 1024 + 1));
  writeFileSync(join(root, 'jobs.py'), 'def run(job): return job');
  const reads = ["args['old_job']", "args['job']"];
  const results = await checkPython(
    root,
    reads.flatMap((read) =>
      ['syntax', 'large', 'jobs'].map((module) => candidate('run', read, module))
    )
  );
  assert.deepEqual(
    results.map(({ reason }) => reason),
    [
      'source_unavailable',
      'source_too_large',
      'parameter_not_found',
      'source_unavailable',
      'source_too_large',
      'source_binding',
    ]
  );
});

test('Python declines a namespace path shadowed by a module in the same import root', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'namespace-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, 'jobs'));
  writeFileSync(join(root, 'jobs', 'worker.py'), 'def run(job): return job\n');
  const check = async () => (await checkPython(root, [candidate('run', "args['job']", 'jobs.worker')]))[0];
  assert.equal((await check()).status, 'compatible');
  writeFileSync(join(root, 'jobs.py'), '');
  assert.deepEqual(await check(), { status: 'unknown', reason: 'ambiguous_module' });
  writeFileSync(join(root, 'jobs', '__init__.py'), '');
  assert.equal((await check()).status, 'compatible');
});

test('Python bounds repeated diagnostics while still matching the final parameter', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'parameters-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const args = Array.from({ length: 128 }, (_, i) => 'arg' + i + '_'.repeat(250));
  writeFileSync(join(root, 'jobs.py'), 'def run(' + args.join(',') + ',job): return job\n');
  const results = await checkPython(root, Array(400).fill(candidate('run', "args['job']")));
  assert.equal(results.length, 400);
  for (const result of results) {
    assert.equal(result.status, 'compatible');
    assert.equal(result.parametersTruncated, true);
    assert.ok(Buffer.byteLength(JSON.stringify(result.parameters)) <= 256);
  }
});
