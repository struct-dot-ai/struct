/**
 * withStruct(nextConfig): puts the SDK and the AI
 * libraries it patches in serverExternalPackages, keeps the app's config, and never throws
 * into the build.
 */
import { readFileSync } from "node:fs";

import { afterEach, describe, expect, it, vi } from "vitest";

import { requestFlushEnabled, resetFlushablesForTests } from "../src/flush.js";
import { STRUCT_SERVER_EXTERNAL_PACKAGES, enableRequestFlush, nextVersion, withStruct } from "../src/next.js";

const STRUCT_PACKAGES = ["@struct-ai/sdk", "openai", "@anthropic-ai/sdk", "@langchain/core"];
const MARKER = { STRUCT_NEXT_FLUSH: "1" };

afterEach(() => {
  vi.restoreAllMocks();
  resetFlushablesForTests();
});

describe("withStruct", () => {
  it("adds the SDK and the AI libraries Struct patches to serverExternalPackages, and the flush marker to env", () => {
    const config = withStruct({ reactStrictMode: true }, { observations: false });
    expect(config).toEqual({ reactStrictMode: true, serverExternalPackages: STRUCT_PACKAGES, env: MARKER });
    expect(STRUCT_SERVER_EXTERNAL_PACKAGES).toEqual(STRUCT_PACKAGES);
  });

  it("keeps the app's entries first and adds only what is missing", () => {
    const config = withStruct({
      serverExternalPackages: ["pg", "openai"],
      output: "standalone",
      env: { API_URL: "https://api.acme.test" },
    });
    expect(config.serverExternalPackages).toEqual([
      "pg",
      "openai",
      "@struct-ai/sdk",
      "@anthropic-ai/sdk",
      "@langchain/core",
    ]);
    expect(config.output).toBe("standalone");
    expect(config.env).toEqual({ API_URL: "https://api.acme.test", STRUCT_NEXT_FLUSH: "1" });
  });

  it("does not change the app's config object or its list", () => {
    const list = ["pg"];
    const env = { API_URL: "https://api.acme.test" };
    const input = { serverExternalPackages: list, env, experimental: { typedRoutes: true } };
    const output = withStruct(input);
    expect(input.serverExternalPackages).toBe(list);
    expect(list).toEqual(["pg"]);
    expect(input.env).toBe(env);
    expect(env).toEqual({ API_URL: "https://api.acme.test" });
    expect(output).not.toBe(input);
    expect(output.experimental).toBe(input.experimental);
  });

  it("changes nothing when applied twice", () => {
    const once = withStruct({ serverExternalPackages: ["pg"] });
    const twice = withStruct(once);
    expect(twice).toBe(once);
    expect(twice.serverExternalPackages).toEqual(["pg", ...STRUCT_PACKAGES]);
    expect(twice.env).toEqual(MARKER);
  });

  it("wraps a config function and passes its arguments through", () => {
    const configFn = vi.fn((phase: string, _ctx: { defaultConfig: object }) => ({ distDir: phase }));
    const wrapped = withStruct(configFn, { observations: false });
    const config = wrapped("phase-production-build", { defaultConfig: {} }) as {
      distDir: string;
      serverExternalPackages: string[];
    };
    expect(configFn).toHaveBeenCalledWith("phase-production-build", { defaultConfig: {} });
    expect(config).toEqual({ distDir: "phase-production-build", serverExternalPackages: STRUCT_PACKAGES, env: MARKER });
  });

  it("wraps an async config function", async () => {
    const wrapped = withStruct(async () => ({ serverExternalPackages: ["prisma"] }), { observations: false });
    await expect(wrapped()).resolves.toEqual({ serverExternalPackages: ["prisma", ...STRUCT_PACKAGES], env: MARKER });
  });

  it("reads a config function's thenable then method once, as await does", async () => {
    let reads = 0;
    const thenable = {
      get then() {
        reads += 1;
        if (reads > 1) throw new Error("then read twice");
        return (resolve: (value: unknown) => void) => resolve({ serverExternalPackages: ["pg"] });
      },
    };
    await expect(withStruct(() => thenable, { observations: false })()).resolves.toEqual({
      serverExternalPackages: ["pg", ...STRUCT_PACKAGES],
      env: MARKER,
    });
    expect(reads).toBe(1);
  });

  it("calls a thenable's then method in a later microtask, as await does", async () => {
    // A config function that finishes setting up in a microtask before its thenable is read.
    const configFunction = () => {
      const state = { ready: false };
      queueMicrotask(() => {
        state.ready = true;
      });
      return { then: (resolve: (value: unknown) => void) => resolve({ distDir: state.ready ? "ready" : "early" }) };
    };
    const native = (await configFunction()) as { distDir: string };
    expect(native.distDir).toBe("ready");
    await expect(withStruct(configFunction)()).resolves.toMatchObject({ distDir: native.distDir });
  });

  it("adopts a callable thenable (a function with a then method), as await does", async () => {
    const callable = Object.assign(() => undefined, {
      then: (resolve: (value: unknown) => void) => resolve({ distDir: "build" }),
    });
    // Without guards, so the adopted config is exactly Struct's packages and the marker.
    await expect(withStruct(() => callable, { observations: false })()).resolves.toEqual({
      distDir: "build",
      serverExternalPackages: STRUCT_PACKAGES,
      env: MARKER,
    });
  });

  it("adopts a thenable that settles with another promise, as await does", async () => {
    const nested = { then: (resolve: (value: unknown) => void) => resolve(Promise.resolve({ distDir: "build" })) };
    // Without guards, so the adopted config is exactly Struct's packages and the marker.
    await expect(withStruct(() => nested, { observations: false })()).resolves.toEqual({
      distDir: "build",
      serverExternalPackages: STRUCT_PACKAGES,
      env: MARKER,
    });

    const boom = new Error("nested rejection");
    const rejects = { then: (resolve: (value: unknown) => void) => resolve(Promise.reject(boom)) };
    await expect(withStruct(() => rejects)()).rejects.toBe(boom);
  });

  it("leaves out a Struct package the app has Next.js bundle (transpilePackages, optimizePackageImports), with a warning", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    for (const name of STRUCT_PACKAGES) {
      for (const config of [
        { transpilePackages: [name], output: "standalone" },
        { experimental: { optimizePackageImports: [name] }, output: "standalone" },
      ]) {
        warn.mockClear();
        const result = withStruct(config) as typeof config & { serverExternalPackages: string[]; env: object };
        expect(result.serverExternalPackages).not.toContain(name);
        expect(result.serverExternalPackages).toEqual(STRUCT_PACKAGES.filter((p) => p !== name));
        expect(result.env).toEqual(MARKER);
        expect(result.output).toBe("standalone");
        expect(config).not.toHaveProperty("serverExternalPackages"); // the app's object unchanged
        expect(warn).toHaveBeenCalledTimes(1);
        expect(String(warn.mock.calls[0]![0])).toContain(`left ${name} out of serverExternalPackages`);
      }
    }
  });

  it("leaves the app's own config-function errors as they are", async () => {
    const boom = new Error("app config failed");
    expect(() => withStruct(() => { throw boom; })()).toThrow(boom);
    await expect(withStruct(async () => { throw boom; })()).rejects.toBe(boom);
  });

  it("returns input it can't use unchanged, with a diagnostic, and never throws", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const notAList = { serverExternalPackages: "openai" };
    const notNames = { serverExternalPackages: ["pg", 42] };
    const envNotObject = { env: "STRUCT_NEXT_FLUSH=1" };
    const array = [1];
    const getterThrows = Object.defineProperty({}, "serverExternalPackages", {
      enumerable: true,
      get() {
        throw new Error("getter boom");
      },
    });
    // A thrown value that can't even be turned into a string (no prototype, so no toString).
    const throwsBareObject = Object.defineProperty({}, "serverExternalPackages", {
      enumerable: true,
      get() {
        throw Object.create(null);
      },
    });
    const inputs = [null, undefined, "next.config", 7, array, notAList, notNames, envNotObject, getterThrows, throwsBareObject];
    for (const input of inputs) {
      expect(withStruct(input)).toBe(input);
    }
    expect(warn).toHaveBeenCalledTimes(10);
    for (const [message] of warn.mock.calls) expect(String(message)).toMatch(/^\[struct-sdk\] withStruct: /);
  });

  it("does not throw when the console itself throws", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {
      throw new Error("console boom");
    });
    expect(withStruct(null)).toBeNull();
  });

  it("enableRequestFlush turns the per-request flush on only for withStruct's marker", () => {
    enableRequestFlush(undefined); // the inlined value without withStruct
    expect(requestFlushEnabled()).toBe(false);
    enableRequestFlush(withStruct({}).env.STRUCT_NEXT_FLUSH);
    expect(requestFlushEnabled()).toBe(true);
  });

  it("is published as @struct-ai/sdk/next for ESM and CommonJS", () => {
    const manifest = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as {
      exports: Record<string, { import: { default: string; types: string }; require: { default: string; types: string } }>;
      tshy: { exports: Record<string, string> };
    };
    expect(manifest.tshy.exports["./next"]).toBe("./src/next.ts");
    expect(manifest.exports["./next"]).toEqual({
      import: { types: "./dist/esm/next.d.ts", default: "./dist/esm/next.js" },
      require: { types: "./dist/commonjs/next.d.ts", default: "./dist/commonjs/next.js" },
    });
  });
});

describe("withStruct and Observations guards", () => {
  type Rule = { use: { loader: string; options: unknown }[]; enforce: string };
  type Webpack = (config: { module: { rules: Rule[] } }, context: Record<string, unknown>) => { module: { rules: Rule[] } };

  function rulesFor(config: { webpack?: unknown }, context: Record<string, unknown>): Rule[] {
    const webpack = config.webpack as Webpack;
    return webpack({ module: { rules: [] } }, context).module.rules;
  }

  it("adds the guard loader to the Node server compilation by default", () => {
    const config = withStruct({ reactStrictMode: true });
    const rules = rulesFor(config, { isServer: true, nextRuntime: "nodejs" });
    expect(rules).toHaveLength(1);
    expect(rules[0].enforce).toBe("pre");
    expect(rules[0].use[0].loader).toBe("@struct-ai/sdk/observations/webpack-loader");
    expect(rulesFor(config, { isServer: false })).toEqual([]);
    expect(rulesFor(config, { isServer: true, nextRuntime: "edge" })).toEqual([]);
  });

  it("passes include, exclude, and preserveFileTracing to the loader (defaulting preserveFileTracing to 'function')", () => {
    const config = withStruct({}, { include: ["src/**"], exclude: ["src/legacy/**"] });
    const [rule] = rulesFor(config, { isServer: true, nextRuntime: "nodejs" });
    expect(rule.use[0].options).toEqual({
      include: ["src/**"],
      exclude: ["src/legacy/**"],
      preserveFileTracing: "function",
    });

    for (const mode of [false, true, "function", "file"] as const) {
      const overridden = withStruct({}, { preserveFileTracing: mode });
      const [overriddenRule] = rulesFor(overridden, { isServer: true, nextRuntime: "nodejs" });
      expect(overriddenRule.use[0].options).toEqual({ preserveFileTracing: mode });
    }
  });

  it("calls the app's own webpack hook first and keeps its rules", () => {
    const appRule = { test: /\.svg$/ };
    const config = withStruct({
      webpack: (webpackConfig: { module: { rules: unknown[] } }) => {
        webpackConfig.module.rules.push(appRule);
        return webpackConfig;
      },
    });
    const rules = rulesFor(config, { isServer: true, nextRuntime: "nodejs" }) as unknown[];
    expect(rules[0]).toBe(appRule);
    expect(rules).toHaveLength(2);
  });

  it("refuses with a warning where Next.js can't say the server compilation targets Node", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const config = withStruct({});
    expect(rulesFor(config, { isServer: true })).toEqual([]);
    expect(String(warn.mock.calls[0]?.[0])).toMatch(/Observations guards left out/);
  });

  it("adds nothing with observations: false or STRUCT_OBSERVATIONS=off", () => {
    expect(withStruct({}, { observations: false })).not.toHaveProperty("webpack");
    process.env.STRUCT_OBSERVATIONS = "off";
    try {
      expect(withStruct({})).not.toHaveProperty("webpack");
    } finally {
      delete process.env.STRUCT_OBSERVATIONS;
    }
  });
});

describe("the Next.js version withStruct decides with", () => {
  it("is the running next executable's, not the working directory's", async () => {
    const { mkdtempSync, mkdirSync, rmSync, writeFileSync } = await import("node:fs");
    const { tmpdir } = await import("node:os");
    const { join } = await import("node:path");
    const root = mkdtempSync(join(tmpdir(), "next-version-"));
    const install = (dir: string, version: string): string => {
      mkdirSync(join(dir, "node_modules", "next", "dist", "bin"), { recursive: true });
      writeFileSync(join(dir, "node_modules", "next", "package.json"), JSON.stringify({ name: "next", version }));
      const bin = join(dir, "node_modules", "next", "dist", "bin", "next");
      writeFileSync(bin, "");
      return bin;
    };
    try {
      writeFileSync(join(root, "package.json"), "{}");
      install(root, "15.5.0");
      const site = join(root, "apps", "site");
      mkdirSync(site, { recursive: true });
      const bin = install(site, "16.1.0");
      // `next build apps/site` from the parent: the app's own Next decides.
      expect(nextVersion(bin, root)).toBe("16.1.0");
      // No executable to go by: the working directory's.
      expect(nextVersion(undefined, root)).toBe("15.5.0");
      expect(nextVersion(undefined, join(tmpdir(), "nowhere-next-version"))).toBeUndefined();
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
