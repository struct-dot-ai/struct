/**
 * The resource carries the runtime, host and OS, so Struct can count which
 * runtimes and versions customers run. Mirrors
 * `sdks/python/tests/test_core.py::TestStructSDKInit::test_resource_carries_host_runtime_and_commit_metadata`.
 */
import { osDetector } from "@opentelemetry/resources";
import { arch, hostname, platform } from "node:os";
import { afterEach, describe, expect, it, vi } from "vitest";

import { runtimeAttributes } from "../src/resource.js";
import { createTestHarness } from "./helpers/span-assertions.js";

const EXPECTED_ARCH: Record<string, string> = { x64: "amd64", arm: "arm32", ppc: "ppc32" };

async function exportedResource(): Promise<Record<string, unknown>> {
  const { sdk, spanExporter } = createTestHarness();
  sdk.getTracer("resource-test").startSpan("probe").end();
  const [span] = spanExporter.getFinishedSpans();
  // Nothing listens on the endpoint; a short budget keeps the flush from waiting on it.
  await sdk.shutdown(50);
  return span.resource.attributes;
}

describe("Resource runtime, host and OS", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("names Node, its version, the host and the OS with OpenTelemetry's values", async () => {
    const attributes = await exportedResource();

    expect(attributes["process.runtime.name"]).toBe("nodejs");
    expect(attributes["process.runtime.version"]).toBe(process.versions.node);
    expect(attributes["process.runtime.description"]).toBe("Node.js");
    expect(attributes["host.name"]).toBe(hostname());
    expect(attributes["host.arch"]).toBe(EXPECTED_ARCH[arch()] ?? arch());
    expect(attributes["os.type"]).toBe(
      platform() === "win32" ? "windows" : platform() === "sunos" ? "solaris" : platform()
    );
    expect(attributes["service.name"]).toBe("test-agent");
  });

  it("sends no command line, executable path, owner or pid", async () => {
    const attributes = await exportedResource();

    for (const key of [
      "process.command",
      "process.command_args",
      "process.executable.name",
      "process.executable.path",
      "process.owner",
      "process.pid",
      "host.id",
    ]) {
      expect(attributes).not.toHaveProperty(key);
    }
  });

  it("names Bun, not the Node version Bun reports for compatibility", () => {
    vi.stubGlobal("Bun", { version: "1.3.2" });

    expect(runtimeAttributes()).toEqual({
      "process.runtime.name": "bun",
      "process.runtime.version": "1.3.2",
      "process.runtime.description": "Bun",
    });
  });

  it("names Deno, not the Node version Deno reports for compatibility", () => {
    vi.stubGlobal("Deno", { version: { deno: "2.5.6" } });

    expect(runtimeAttributes()).toEqual({
      "process.runtime.name": "deno",
      "process.runtime.version": "2.5.6",
      "process.runtime.description": "Deno",
    });
  });

  it("keeps the other keys and stays initialized when a detector throws", async () => {
    vi.spyOn(osDetector, "detect").mockImplementation(() => {
      throw new Error("test: os detector boom");
    });

    const attributes = await exportedResource();

    expect(attributes).not.toHaveProperty("os.type");
    expect(attributes["process.runtime.name"]).toBe("nodejs");
    expect(attributes["host.arch"]).toBe(EXPECTED_ARCH[arch()] ?? arch());
  });
});
