import type { Attributes } from "@opentelemetry/api";
import { envDetector, osDetector, processDetector } from "@opentelemetry/resources";
import { arch, hostname } from "node:os";

const RUNTIME_KEYS = [
  "process.runtime.name",
  "process.runtime.version",
  "process.runtime.description",
] as const;

type Globals = {
  Bun?: { version?: unknown };
  Deno?: { version?: { deno?: unknown } };
};

function detectIdentity() {
  try {
    const attrs = envDetector.detect().attributes ?? {};
    const label = (key: string) => {
      const value = Object.hasOwn(attrs, key) ? attrs[key] : undefined;
      return typeof value === "string" && value.trim() !== "" ? value : undefined;
    };
    return {
      name: label("service.name"),
      version: label("service.version"),
      current: label("deployment.environment.name"),
      legacy: label("deployment.environment"),
    };
  } catch {
    return undefined;
  }
}

export function privateIdentity(name?: string, version?: string, environment?: string) {
  const detected = name == null || version == null || environment == null ? detectIdentity() : undefined;
  const scope = environment ?? detected?.current ?? detected?.legacy ?? "development";
  return {
    "service.name": name ?? detected?.name ?? "default-agent",
    "service.version": version ?? detected?.version ?? "0.0.0",
    "deployment.environment.name": scope,
    "deployment.environment": environment ?? detected?.legacy ?? scope,
  };
}

/** OpenTelemetry's own `host.arch` mapping for Node's `os.arch()` names (its
 * `normalizeArch`, which `@opentelemetry/resources` does not export). Struct
 * does not run its host detector: that one also reads `host.id`, which spawns a
 * process on macOS and Windows. */
function hostArch(nodeArch: string): string {
  switch (nodeArch) {
    case "arm":
      return "arm32";
    case "ppc":
      return "ppc32";
    case "x64":
      return "amd64";
    default:
      return nodeArch;
  }
}

/** Which JavaScript runtime this is. Bun and Deno also expose a Node-compatible
 * `process.versions.node`, so OpenTelemetry's process detector, which always
 * reports Node.js, is used only on Node. */
export function runtimeAttributes(globals: Globals = globalThis as Globals): Attributes {
  const bun = globals.Bun?.version;
  if (typeof bun === "string" && bun) {
    return { "process.runtime.name": "bun", "process.runtime.version": bun, "process.runtime.description": "Bun" };
  }
  const deno = globals.Deno?.version?.deno;
  if (typeof deno === "string" && deno) {
    return { "process.runtime.name": "deno", "process.runtime.version": deno, "process.runtime.description": "Deno" };
  }
  // Only the runtime keys: the detector also reads the command line, which can carry secrets.
  const detected = processDetector.detect().attributes ?? {};
  const attributes: Attributes = {};
  for (const key of RUNTIME_KEYS) {
    const value = detected[key];
    if (typeof value === "string" && value) attributes[key] = value;
  }
  return attributes;
}

/** Host, OS and runtime metadata for Struct's resource.
 * Each part is detected on its own, so one failing leaves the others, and this never throws. */
export function detectedAttributes(): Attributes {
  const attributes: Attributes = {};
  const parts: Array<() => Attributes> = [
    () => ({ "host.name": hostname(), "host.arch": hostArch(arch()) }),
    () => {
      const osType = osDetector.detect().attributes?.["os.type"];
      return typeof osType === "string" && osType ? { "os.type": osType } : {};
    },
    () => runtimeAttributes(),
  ];
  for (const part of parts) {
    try {
      for (const [key, value] of Object.entries(part())) {
        if (value !== undefined && value !== "") attributes[key] = value;
      }
    } catch {
      // Metadata is optional; a failed probe must not disable the SDK.
    }
  }
  return attributes;
}
