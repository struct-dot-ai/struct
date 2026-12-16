import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { SDK_VERSION } from "../src/version.js";

describe("SDK_VERSION", () => {
  it("matches package.json (drift guard)", () => {
    const pkg = JSON.parse(
      readFileSync(join(dirname(fileURLToPath(import.meta.url)), "..", "package.json"), "utf8"),
    );
    expect(SDK_VERSION).toBe(pkg.version);
  });
});
