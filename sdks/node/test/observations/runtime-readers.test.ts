/**
 * The capture core's value reads and the async-ending checks against hostile values
 * ("Reading values without running app code", "Async functions"): no getter, Proxy trap,
 * `toString`, `valueOf`, `Symbol.toPrimitive`, `then` or species code ever runs.
 */
import { afterEach, describe, expect, it } from 'vitest';

import { attachReaction, classifyAsyncReturn, Ending, isPlainPromise } from '../../src/observations/runtime/async-ending.js';
import { hexBytes } from '../../src/observations/runtime/core/codec.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { blank } from '../../src/observations/runtime/primordials.js';
import {
  BLOCKED,
  BOOL,
  compilePath,
  INT,
  LIMIT,
  LongText,
  MISMATCH,
  MISMATCH_STEP,
  MISSING,
  type Root,
  type Scope,
  STRING,
  STRING_LIMIT,
  typed,
  WITHHELD,
} from '../../src/observations/runtime/core/values.js';

function scope(args: unknown[], raised: unknown = undefined): Scope {
  return { self: undefined, args, result: undefined, raised, start: null, elapsedNs: 0 };
}

const ARG: Root = { kind: 'arg', index: 0 };

/** One step from the first argument: an own data property, or a Map entry when keyed. */
function property(value: unknown, name: string, keyed = false): unknown {
  return compilePath(ARG, [{ name, keyed }])(scope([value]));
}

function mapEntry(value: unknown, name: string): unknown {
  return property(value, name, true);
}

function errorField(thrown: unknown, field: 'type' | 'message' | 'stacktrace' | 'is_cancellation'): unknown {
  return compilePath({ kind: 'exception', field }, [])(scope([], thrown));
}

const touched = { count: 0 };
const touch = (): void => {
  touched.count++;
};

/** A Proxy whose every trap counts. */
function trapped(target: object): object {
  return new Proxy(target, {
    get: () => (touch(), 1),
    getOwnPropertyDescriptor: () => (touch(), undefined),
    getPrototypeOf: () => (touch(), null),
    has: () => (touch(), false),
    ownKeys: () => (touch(), []),
  });
}

afterEach(() => {
  const count = touched.count;
  touched.count = 0;
  expect(count).toBe(0);
});

describe('value reads', () => {
  it('reads own data properties only: getters, Proxies and private fields are never run', () => {
    class Secret {
      #hidden = 'private';
      visible = 'yes';
      reveal(): string {
        return this.#hidden;
      }
    }
    const object = {
      plain: 'value',
      get getter() {
        touch();
        return 'never';
      },
      set setter(_: unknown) {
        touch();
      },
    };
    expect(property(object, 'plain')).toBe('value');
    expect(property(object, 'getter')).toBe(BLOCKED);
    expect(property(object, 'setter')).toBe(BLOCKED);
    expect(property(object, 'absent')).toBe(MISSING);
    expect(property(trapped({ plain: 1 }), 'plain')).toBe(BLOCKED);
    expect(property(new Secret(), 'visible')).toBe('yes');
    expect(property(new Secret(), '#hidden')).toBe(MISSING);
    // Inherited properties are not own.
    expect(property(Object.create({ inherited: 1 }), 'inherited')).toBe(MISSING);
    // A withheld value and a Proxy as the root itself are blocked.
    expect(compilePath(ARG, [])(scope([WITHHELD]))).toBe(BLOCKED);
    expect(compilePath(ARG, [])(scope([trapped({})]))).toBe(BLOCKED);
  });

  it("an app's Object.prototype.value can't make an accessor read as data", () => {
    const object = {
      get getter() {
        touch();
        return 1;
      },
    };
    let read: unknown;
    // Nothing but the read runs while the prototype is polluted: any descriptor object an
    // engine or a test library builds would inherit the accessor too.
    Reflect.defineProperty(Object.prototype, 'value', {
      configurable: true,
      get() {
        touch();
        return 'polluted';
      },
    });
    try {
      read = property(object, 'getter');
    } finally {
      delete (Object.prototype as { value?: unknown }).value;
    }
    expect(read).toBe(BLOCKED);
  });

  it('reads Map entries with the saved built-ins, never a subclass override or a Proxy', () => {
    class Sneaky extends Map<string, string> {
      override get(name: string): string | undefined {
        touch();
        return super.get(name);
      }
      override has(name: string): boolean {
        touch();
        return super.has(name);
      }
    }
    const map = new Sneaky([['k', 'v']]);
    expect(mapEntry(map, 'k')).toBe('v');
    expect(mapEntry(map, 'absent')).toBe(MISSING);
    expect(mapEntry(trapped(new Map([['k', 'v']])), 'k')).toBe(BLOCKED);
    expect(mapEntry({ k: 'v' }, 'k')).toBe('v');
    // A stored step never reads a Map entry.
    expect(property(new Map([['k', 'v']]), 'k')).toBe(MISSING);
  });

  it('reads list positions only from own data elements of plain arrays and built-in typed arrays', () => {
    const at = (value: unknown, index: number): unknown => compilePath(ARG, [{ index: true, at: index }])(scope([value]));
    const items = [{ id: 'first' }, 'second'];
    expect(at(items, 0)).toEqual({ id: 'first' });
    expect(compilePath(ARG, [{ index: true, at: 0 }, { name: 'id', keyed: false }])(scope([items]))).toBe('first');
    expect(at(items, 1)).toBe('second');
    expect(at(items, 2)).toBe(MISSING);
    expect(at(items, 2147483647)).toBe(MISSING);
    // A hole, and an element holding undefined, read as missing; nothing is inherited.
    const sparse: unknown[] = [];
    sparse[3] = 'set';
    expect(at(sparse, 0)).toBe(MISSING);
    expect(at([undefined], 0)).toBe(MISSING);
    Reflect.defineProperty(Array.prototype, '5', {
      configurable: true,
      get() {
        touch();
        return 'inherited';
      },
    });
    try {
      expect(at([], 5)).toBe(MISSING);
    } finally {
      delete (Array.prototype as unknown as Record<string, unknown>)['5'];
    }
    // An element defined with a getter is never called.
    const withGetter: unknown[] = [];
    Reflect.defineProperty(withGetter, '0', { enumerable: true, get: () => (touch(), 'never') });
    expect(at(withGetter, 0)).toBe(BLOCKED);
    // Typed arrays read their elements; past the end or a detached buffer reads as missing.
    expect(at(new Uint8Array([7, 8]), 1)).toBe(8);
    expect(at(new Float64Array([1.5]), 0)).toBe(1.5);
    expect(at(new BigInt64Array([5n]), 0)).toBe(5n);
    expect(at(new Int32Array(1), 1)).toBe(MISSING);
    const detached = new Uint8Array(new ArrayBuffer(4));
    structuredClone(detached.buffer, { transfer: [detached.buffer] });
    expect(at(detached, 0)).toBe(MISSING);
    // Subclasses, Proxies, Maps, Sets, iterators, arguments and plain objects are blocked.
    class Items extends Array<unknown> {}
    expect(at(Items.from([1]), 0)).toBe(BLOCKED);
    expect(at(Buffer.from([1]), 0)).toBe(BLOCKED);
    expect(at(trapped([1]), 0)).toBe(BLOCKED);
    expect(at(new Map([[0, 'zero']]), 0)).toBe(BLOCKED);
    expect(at(new Set([1]), 0)).toBe(BLOCKED);
    expect(at([1][Symbol.iterator](), 0)).toBe(BLOCKED);
    expect(at((function (..._: unknown[]) {
      // eslint-disable-next-line prefer-rest-params
      return arguments;
    })(1), 0)).toBe(BLOCKED);
    expect(at({ 0: 'zero' }, 0)).toBe(BLOCKED);
    expect(at(WITHHELD, 0)).toBe(BLOCKED);
    // Primitives: null and undefined are missing, the rest a mismatch.
    expect(at(null, 0)).toBe(MISSING);
    expect(at(undefined, 0)).toBe(MISSING);
    expect(at('text', 0)).toBe(MISMATCH_STEP);
    expect(at(3, 0)).toBe(MISMATCH_STEP);
    // A quoted '0' is still a key step, which reads an array's own element by name.
    expect(property(items, '0')).toEqual({ id: 'first' });
  });

  it('never coerces: objects with toString, valueOf and Symbol.toPrimitive are not strings, numbers or booleans', () => {
    const coercing = {
      toString: () => (touch(), 'x'),
      valueOf: () => (touch(), 1),
      [Symbol.toPrimitive]: () => (touch(), 'x'),
    };
    const read = compilePath(ARG, []);
    for (const type of [STRING, INT, BOOL]) expect(typed(read, type)(scope([coercing]))).toBe(MISMATCH);
  });

  it('reads exception fields with no hooks: name getters, object-valued names and stack accessors', () => {
    class OwnNameGetter extends Error {}
    const ownName = new OwnNameGetter('own');
    Object.defineProperty(ownName, 'name', {
      get() {
        touch();
        return 'x';
      },
    });
    class InheritedNameGetter extends Error {
      override get name(): string {
        touch();
        return 'y';
      }
    }
    const objectName = new Error('object name');
    Object.defineProperty(objectName, 'name', {
      value: { toString: () => (touch(), 'n'), valueOf: () => (touch(), 1), [Symbol.toPrimitive]: () => (touch(), 'n') },
    });
    const messageGetter = new Error('m');
    Object.defineProperty(messageGetter, 'message', {
      get() {
        touch();
        return 'never';
      },
    });
    const before = { own: { ...Object.getOwnPropertyDescriptors(ownName) } };
    expect(errorField(ownName, 'type')).toBe('OwnNameGetter');
    expect(errorField(new InheritedNameGetter('inherited'), 'type')).toBe('InheritedNameGetter');
    expect(errorField(objectName, 'type')).toBe('Error');
    expect(errorField(objectName, 'message')).toBe('object name');
    expect(errorField(messageGetter, 'message')).toBe(BLOCKED);
    // V8's `stack` is an accessor on current Node: blocked, never formatted.
    const stackDescriptor = Object.getOwnPropertyDescriptor(new Error('s'), 'stack');
    expect(errorField(new Error('s'), 'stacktrace')).toBe(stackDescriptor && 'value' in stackDescriptor ? expect.any(String) : BLOCKED);
    const stored = new Error('stored');
    Object.defineProperty(stored, 'stack', { value: 'Error: stored\n    at a (a.js:1:1)' });
    expect(errorField(stored, 'stacktrace')).toBe('Error: stored\n    at a (a.js:1:1)');
    expect(errorField('plain', 'type')).toBe('string');
    expect(errorField('plain', 'message')).toBe(MISSING);
    expect(errorField(trapped(new Error('p')), 'type')).toBe(BLOCKED);
    expect(errorField(new DOMException('stop', 'AbortError'), 'is_cancellation')).toBe(true);
    expect(errorField(new DOMException('slow', 'TimeoutError'), 'is_cancellation')).toBe(true);
    expect(errorField(new DOMException('x', 'DataError'), 'is_cancellation')).toBe(false);
    expect(errorField(Object.assign(new Error('fake'), { name: 'AbortError' }), 'is_cancellation')).toBe(false);
    // Reading changed nothing on the thrown object.
    expect(Object.getOwnPropertyDescriptors(ownName)).toEqual(before.own);
  });

  it('keeps only BigInts that fit 64 signed bits', () => {
    const read = typed(compilePath(ARG, []), INT);
    expect(read(scope([-(2n ** 63n)]))).toBe(-(2n ** 63n));
    expect(read(scope([2n ** 63n]))).toBe(LIMIT);
    expect(read(scope([2 ** 53]))).toBe(MISMATCH);
  });
});

describe('captured text', () => {
  const asText = (value: unknown): unknown => typed(compilePath(ARG, []), STRING)(scope([value]));

  it('keeps text up to the byte limit whole, cuts longer text at a character, and refuses a lone surrogate before the cut', () => {
    const whole = 'é'.repeat(STRING_LIMIT / 2);
    expect(asText(whole)).toBe(whole);
    expect(asText('')).toBe('');
    // 2,047 two-byte characters then a four-byte pair: the pair would pass the limit, so it is cut.
    const long = asText('é'.repeat(STRING_LIMIT / 2 - 1) + '😀' + 'x');
    expect(long).toBeInstanceOf(LongText);
    expect((long as LongText).prefix).toBe('é'.repeat(STRING_LIMIT / 2 - 1));
    // Invalid text: the field's state 7, whichever check finds it.
    expect(asText('a\ud800b')).toMatchObject({ state: 7, present: true });
    expect(asText('a\udc00\ud800')).toMatchObject({ state: 7, present: true });
    // A lone surrogate past the limit is outside the kept prefix.
    const prefix = asText('x'.repeat(STRING_LIMIT) + '\ud800');
    expect((prefix as LongText).prefix).toBe('x'.repeat(STRING_LIMIT));
  });

  it('cuts long two-byte text at the same prefix whether its tail is valid or ends in a lone surrogate', () => {
    const kept = 'Ā'.repeat(STRING_LIMIT / 2);
    for (const tail of [STRING_LIMIT, 1 << 20]) {
      const valid = 'Ā'.repeat(STRING_LIMIT / 2 + tail);
      const broken = valid.slice(0, -1) + '\ud800';
      for (const text of [valid, broken]) {
        const read = asText(text);
        expect(read).toBeInstanceOf(LongText);
        expect((read as LongText).prefix).toBe(kept);
      }
    }
    // Text of at most `STRING_LIMIT` units still refuses a lone surrogate inside the kept part.
    expect(asText('Ā'.repeat(100) + '\ud800' + 'Ā'.repeat(100))).toMatchObject({ state: 7, present: true });
  });
});

describe('per-call arrays', () => {
  it('blank arrays hold own elements, so filling them runs no setter an app put on Array.prototype or Object.prototype', () => {
    const ran: string[] = [];
    const saved: [object, string, PropertyDescriptor | undefined][] = [];
    for (const target of [Array.prototype, Object.prototype]) {
      for (const key of ['0', '1', '2']) {
        saved.push([target, key, Object.getOwnPropertyDescriptor(target, key)]);
        Object.defineProperty(target, key, {
          configurable: true,
          get: () => (ran.push(`get ${key}`), undefined),
          set: () => ran.push(`set ${key}`),
        });
      }
    }
    let list: unknown[];
    try {
      list = blank(3);
      for (let i = 0; i < 3; i++) list[i] = i * 2;
    } finally {
      for (const [target, key, descriptor] of saved) {
        if (descriptor) Object.defineProperty(target, key, descriptor);
        else delete (target as Record<string, unknown>)[key];
      }
    }
    expect(ran).toEqual([]);
    expect(list).toEqual([0, 2, 4]);
    expect(Object.keys(list)).toEqual(['0', '1', '2']);
    expect(blank(0)).toEqual([]);
  });
});

describe('active trace context', () => {
  const traceId = '0AF7651916cd43dD8448eb211c80319c';
  const spanId = 'B7ad6B7169203331';
  const idBytes = (traceId + spanId).toLowerCase();
  const hex = (bytes: Uint8Array): string => Buffer.from(bytes).toString('hex');

  /** What a capture records: the active context read once, and the IDs the batcher accepts. */
  function readWith(active: () => unknown): () => string | null {
    const core = new Core(active) as unknown as { readTrace(): { traceId: string; spanId: string; flags: number } | null };
    return () => {
      const context = core.readTrace();
      if (context === null) return null;
      const trace = hexBytes(context.traceId, 16);
      const span = trace === null ? null : hexBytes(context.spanId, 8);
      if (trace === null || span === null) return null;
      return hex(trace) + hex(span) + (context.flags & 0xff).toString(16).padStart(2, '0');
    };
  }

  it('reads the active context and flags on every call, even when the IDs repeat', () => {
    const spanContext = { traceId, spanId, traceFlags: 1 };
    let active: unknown = spanContext;
    let reads = 0;
    const read = readWith(() => (reads++, active));
    expect(read()).toBe(idBytes + '01');
    spanContext.traceFlags = 0x102;
    expect(read()).toBe(idBytes + '02');
    spanContext.spanId = '0000000000000001';
    expect(read()).toBe(traceId.toLowerCase() + spanContext.spanId + '02');
    spanContext.traceId = '00000000000000000000000000000001';
    expect(read()).toBe(spanContext.traceId + spanContext.spanId + '02');
    active = null;
    expect(read()).toBeNull();
    expect(reads).toBe(5);
  });

  it('refuses invalid or unsafe live contexts after a valid read', () => {
    const valid = { traceId, spanId, traceFlags: 1 };
    let active: unknown = valid;
    const read = readWith(() => active);
    expect(read()).toBe(idBytes + '01');
    const invalid: unknown[] = [
      { ...valid, traceId: traceId.slice(1) },
      { ...valid, traceId: '1'.repeat(32), spanId: 'fedcba987654321g' },
      { ...valid, traceId: '0'.repeat(32) },
      { ...valid, spanId: '0'.repeat(16) },
      {
        ...valid,
        get traceFlags() {
          touch();
          return 1;
        },
      },
      { ...valid, traceFlags: { valueOf: () => (touch(), 1) } },
      Object.assign(Object.create({ traceFlags: 1 }), { traceId, spanId }),
      trapped(valid),
    ];
    for (const value of invalid) {
      active = value;
      expect(read()).toBeNull();
      expect(read()).toBeNull();
      active = valid;
      expect(read()).toBe(idBytes + '01');
    }
    active = () => {
      throw new Error('context manager failed');
    };
    const throwing = readWith(() => (active as () => unknown)());
    expect(throwing()).toBeNull();
  });

  it('decodes IDs with the saved charCodeAt after it is replaced', () => {
    const read = readWith(() => ({ traceId, spanId, traceFlags: 1 }));
    const charCodeAt = String.prototype.charCodeAt;
    let ids: string | null;
    try {
      String.prototype.charCodeAt = () => (touch(), -1);
      ids = read();
    } finally {
      String.prototype.charCodeAt = charCodeAt;
    }
    expect(ids).toBe(idBytes + '01');
  });
});

describe('async endings', () => {
  it('follows only a plain native promise, through built-ins', () => {
    expect(classifyAsyncReturn(1)).toBe(Ending.Final);
    expect(classifyAsyncReturn(null)).toBe(Ending.Final);
    expect(classifyAsyncReturn({ n: 1 })).toBe(Ending.Final);
    expect(classifyAsyncReturn({ then: 5 })).toBe(Ending.Final);
    expect(classifyAsyncReturn(Promise.resolve(1))).toBe(Ending.Promise);

    class Sub extends Promise<number> {}
    const ownThen = Promise.resolve(1);
    Object.defineProperty(ownThen, 'then', { value: () => touch() });
    const ownConstructor = Promise.resolve(1);
    Object.defineProperty(ownConstructor, 'constructor', { value: Sub });
    const thenGetter = {
      get then() {
        touch();
        return undefined;
      },
    };
    const inheritedThen = Object.create({ then: () => touch() });
    const spoof = Object.create(Promise.prototype);
    const cases: unknown[] = [
      Sub.resolve(1),
      ownThen,
      ownConstructor,
      thenGetter,
      inheritedThen,
      spoof,
      trapped(Promise.resolve(1)),
      trapped({}),
      { then: () => touch() },
    ];
    for (const value of cases) expect(classifyAsyncReturn(value)).toBe(Ending.Blocked);
  });

  it('refuses a promise once the built-ins adoption uses were replaced', () => {
    const then = Object.getOwnPropertyDescriptor(Promise.prototype, 'then')!;
    const species = Object.getOwnPropertyDescriptor(Promise, Symbol.species)!;
    try {
      Object.defineProperty(Promise.prototype, 'then', { ...then, value: then.value });
      expect(isPlainPromise(Promise.resolve(1))).toBe(true);
      Object.defineProperty(Promise, Symbol.species, {
        ...species,
        get() {
          touch();
          return Promise;
        },
      });
      expect(isPlainPromise(Promise.resolve(1))).toBe(false);
    } finally {
      Object.defineProperty(Promise, Symbol.species, species);
    }
    expect(isPlainPromise(Promise.resolve(1))).toBe(true);
  });

  it('refuses a species replaced by a data property without running an inherited getter', () => {
    const species = Object.getOwnPropertyDescriptor(Promise, Symbol.species)!;
    let ran = 0;
    let plain: boolean | undefined;
    const promise = Promise.resolve(1);
    try {
      Object.defineProperty(Promise, Symbol.species, { value: Promise, configurable: true, writable: true });
      Object.defineProperty(Object.prototype, 'get', {
        get() {
          ran++;
          return species.get;
        },
        configurable: true,
      });
      // Nothing else runs while `Object.prototype.get` exists: every descriptor object inherits it.
      plain = isPlainPromise(promise);
    } finally {
      delete (Object.prototype as { get?: unknown }).get;
      Object.defineProperty(Promise, Symbol.species, species);
    }
    expect(plain).toBe(false);
    expect(ran).toBe(0);
    expect(isPlainPromise(Promise.resolve(1))).toBe(true);
  });

  it('looks for then through at most 64 objects of a prototype chain', () => {
    const chain = (length: number): object => {
      let value: object = Object.create(null) as object;
      for (let i = 1; i < length; i++) value = Object.create(value) as object;
      return value;
    };
    // 64 objects with no `then`: a final value. 65: past the lookup's bound, so blocked.
    expect(classifyAsyncReturn(chain(64))).toBe(Ending.Final);
    expect(classifyAsyncReturn(chain(65))).toBe(Ending.Blocked);
  });

  it("a reaction never changes the promise's value or adds an unhandled rejection", async () => {
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    try {
      const reason = new Error('rejected');
      const rejected = Promise.reject(reason);
      const seen: unknown[] = [];
      expect(attachReaction(rejected, () => undefined, (r) => seen.push(r))).toBe(true);
      await expect(rejected).rejects.toBe(reason);
      const fulfilled = Promise.resolve(3);
      expect(
        attachReaction(
          fulfilled,
          () => {
            throw new Error('a faulty reaction');
          },
          () => undefined
        )
      ).toBe(true);
      expect(await fulfilled).toBe(3);
      await new Promise((resolve) => setImmediate(resolve));
      expect(seen).toEqual([reason]);
    } finally {
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
  });
});
