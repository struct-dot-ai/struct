/**
 * `safe()` helper tests — fault-isolation T8.
 *
 * Mirrors `TestSafeHelper` in `sdks/python/tests/test_fault_isolation.py`.
 */
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  firstFailureLogged,
  safe,
  type InternalLogger,
} from "../../src/core.js";

interface CapturedCall {
  level: "info" | "warn" | "debug";
  msg: string;
  args: unknown[];
}

function makeCapturingLogger(): {
  logger: InternalLogger;
  calls: CapturedCall[];
} {
  const calls: CapturedCall[] = [];
  const logger: InternalLogger = {
    info: (msg, ...args) => calls.push({ level: "info", msg, args }),
    warn: (msg, ...args) => calls.push({ level: "warn", msg, args }),
    debug: (msg, ...args) => calls.push({ level: "debug", msg, args }),
  };
  return { logger, calls };
}

describe("safe() helper", () => {
  beforeEach(() => {
    firstFailureLogged.clear();
  });
  afterEach(() => {
    firstFailureLogged.clear();
  });

  it("swallows the exception thrown by fn", () => {
    const { logger } = makeCapturingLogger();
    expect(() =>
      safe(() => {
        throw new Error("nope");
      }, "t1", logger)
    ).not.toThrow();
  });

  it("first failure per site logs WARN, subsequent log DEBUG (with the error)", () => {
    const { logger, calls } = makeCapturingLogger();
    const err = new Error("kaboom");

    safe(() => { throw err; }, "my-site", logger);
    safe(() => { throw err; }, "my-site", logger);
    safe(() => { throw err; }, "my-site", logger);

    expect(calls).toHaveLength(3);
    expect(calls.map((c) => c.level)).toEqual(["warn", "debug", "debug"]);
    // The error is attached to every call so debug-level inspection has the stack.
    for (const call of calls) {
      expect(call.args).toContain(err);
      expect(call.msg).toContain("my-site");
    }
  });

  it("each distinct site gets its own first-failure WARN", () => {
    const { logger, calls } = makeCapturingLogger();

    safe(() => { throw new Error("x"); }, "alpha", logger);
    safe(() => { throw new Error("x"); }, "beta", logger);
    safe(() => { throw new Error("x"); }, "alpha", logger);

    expect(calls.map((c) => c.level)).toEqual(["warn", "warn", "debug"]);
  });

  it("does not log when fn does not throw", () => {
    const { logger, calls } = makeCapturingLogger();
    const sideEffects: number[] = [];

    safe(() => { sideEffects.push(1); }, "happy-path", logger);
    safe(() => { sideEffects.push(1); }, "happy-path", logger);

    expect(sideEffects).toEqual([1, 1]);
    expect(calls).toHaveLength(0);
  });

  it("swallows even when the logger ITSELF throws (default logger reaches host-mutable console.warn)", () => {
    const throwingLogger: InternalLogger = {
      info: () => {
        throw new Error("log boom");
      },
      warn: () => {
        throw new Error("log boom");
      },
      debug: () => {
        throw new Error("log boom");
      },
    };
    expect(() =>
      safe(() => {
        throw new Error("op boom");
      }, "throwing-logger-site", throwingLogger)
    ).not.toThrow();
    // Second call at the same site hits the debug branch — also must not throw.
    expect(() =>
      safe(() => {
        throw new Error("op boom");
      }, "throwing-logger-site", throwingLogger)
    ).not.toThrow();
  });

  it("non-Error throws (string, object) are still suppressed", () => {
    const { logger, calls } = makeCapturingLogger();

    expect(() =>
      safe(() => { throw "string-error"; }, "str-site", logger)
    ).not.toThrow();
    expect(() =>
      safe(() => { throw { custom: true }; }, "obj-site", logger)
    ).not.toThrow();

    // Both produce a single WARN (different sites).
    expect(calls.map((c) => c.level)).toEqual(["warn", "warn"]);
  });
});
