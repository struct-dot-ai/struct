// Shared preserveFileTracing fixture, mode matrix, fake runtime, and assertions for
// the esbuild and Vite/Rollup built-SDK smoke suites.
import { writeFileSync } from "node:fs";
import { join } from "node:path";

export const FILE_TRACING_DATA = "ft-smoke";

export const FILE_TRACING_PROBE_SOURCE = `import { readFileSync } from "node:fs";
export function helper(file) {
  return readFileSync(file, "utf8");
}
export function sibling(n) {
  return n + 1;
}
`;

export const FILE_TRACING_MODES = [
  { label: "omitted", opts: {} },
  { label: "false", opts: { preserveFileTracing: false } },
  { label: "true", opts: { preserveFileTracing: true } },
  { label: "function", opts: { preserveFileTracing: "function" } },
  { label: "file", opts: { preserveFileTracing: "file" } },
];

export const EXPECTED_FILE_TRACING = {
  omitted: {
    guards: [1, 1],
    calls: [
      ["enter", "helper"],
      ["exit", "helper", 0, FILE_TRACING_DATA],
      ["enter", "sibling"],
      ["exit", "sibling", 0, 42],
    ],
  },
  false: {
    guards: [1, 1],
    calls: [
      ["enter", "helper"],
      ["exit", "helper", 0, FILE_TRACING_DATA],
      ["enter", "sibling"],
      ["exit", "sibling", 0, 42],
    ],
  },
  true: {
    guards: [0, 1],
    calls: [
      ["enter", "sibling"],
      ["exit", "sibling", 0, 42],
    ],
  },
  function: {
    guards: [0, 1],
    calls: [
      ["enter", "sibling"],
      ["exit", "sibling", 0, 42],
    ],
  },
  file: {
    guards: [0, 0],
    calls: [],
  },
};

export function writeFileTracingFixture(appDir) {
  writeFileSync(join(appDir, "ft-data.txt"), FILE_TRACING_DATA);
  writeFileSync(join(appDir, "src", "ft-probe.js"), FILE_TRACING_PROBE_SOURCE);
}

/**
 * Generates an executable snippet that imports one built `ft-probe` bundle under a fresh
 * fake runtime and records its return values, guard counts, and enter/exit calls.
 */
export const FAKE_RUNTIME_RUNNER_SNIPPET = `
async function runProbe(entry, tag) {
  const KEY = Symbol.for("struct.observations.runtime/1");
  const calls = [];
  let next = 0;
  globalThis[KEY] = {
    module(_id, _file, sites) {
      const syms = new Map();
      return {
        slots: sites.map(() => 1),
        enter(slot) {
          const t = ++next;
          syms.set(t, sites[slot].symbol);
          calls.push(["enter", sites[slot].symbol]);
          return t;
        },
        exit(t, kind, val) {
          calls.push(["exit", syms.get(t), kind, val]);
        },
      };
    },
  };
  try {
    const mod = await import(entry + "?t=" + tag);
    const values = [mod.helper("ft-data.txt"), mod.sibling(41)];
    const guards = [
      (String(mod.helper).match(/\\.enter\\(\\)/g) ?? []).length,
      (String(mod.sibling).match(/\\.enter\\(\\)/g) ?? []).length,
    ];
    return { values, guards, calls };
  } finally {
    delete globalThis[KEY];
  }
}
`;

export function recordFileTracingChecks(checks, prefix, results) {
  for (const r of results) {
    const exp = EXPECTED_FILE_TRACING[r.label];
    const toolPrefix = r.tool ? `${r.tool} ` : `${prefix} `;
    checks[
      `${toolPrefix}preserveFileTracing=${r.label}: guards ${exp.guards.join("/")}, unchanged values and fake-runtime calls`
    ] =
      JSON.stringify(r.values) === JSON.stringify([FILE_TRACING_DATA, 42]) &&
      JSON.stringify(r.guards) === JSON.stringify(exp.guards) &&
      JSON.stringify(r.calls) === JSON.stringify(exp.calls);
  }
}
