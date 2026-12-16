/**
 * The CommonJS copies of OpenAI 5 and 6 expose `Responses` where the integration looks for it.
 * `test/cjs-consumer.test.ts` runs the built CommonJS SDK against OpenAI 6 only:
 * its child process resolves `openai` from the package's own dependencies, which the v5 alias
 * can't reach. This loads each version's CommonJS export with `require` and checks the shape.
 */
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";

import { describe, expect, it } from "vitest";

import { collectResponsesClasses } from "../../src/integrations/openai.js";

const versions = [
  ["6", new URL("../../package.json", import.meta.url)],
  ["5", new URL("../fixtures/openai-v5/package.json", import.meta.url)],
] as const;

/** The version in the nearest `package.json` named `openai` above `file`. */
function versionOf(file: string): string {
  for (let dir = dirname(file); dir !== dirname(dir); dir = dirname(dir)) {
    const manifest = join(dir, "package.json");
    if (!existsSync(manifest)) continue;
    const parsed = JSON.parse(readFileSync(manifest, "utf8")) as { name?: string; version: string };
    if (parsed.name === "openai") return parsed.version;
  }
  throw new Error(`no openai package.json above ${file}`);
}

describe("the CommonJS copy of openai", () => {
  it.each(versions)("version %s exposes Responses.prototype.create to the integration", (major, anchor) => {
    const load = createRequire(anchor);
    expect(versionOf(load.resolve("openai")).split(".")[0]).toBe(major);
    const classes = collectResponsesClasses(load("openai"));
    expect(classes).toHaveLength(1);
    expect(typeof classes[0]!.prototype.create).toBe("function");
  });
});
