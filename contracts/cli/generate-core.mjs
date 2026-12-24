import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";

const file = name => new URL(name, import.meta.url);

// Select the CLI's operations from the Rust contract, with every schema they reach.
// Response descriptions become "HTTP <status>" so prose edits in Rust leave core.json alone.
export function coreContract(rust, ids) {
  const wanted = new Set(ids);
  assert.equal(wanted.size, ids.length, "duplicate operation ID in core-operations.json");
  const paths = {};
  const refs = [];
  const collect = node => JSON.stringify(node, (key, value) => {
    if (key === "$ref") refs.push(value);
    return value;
  });
  for (const [path, item] of Object.entries(rust.paths)) {
    for (const [method, operation] of Object.entries(item)) {
      if (!wanted.delete(operation.operationId)) continue;
      const copy = { ...operation };
      if (operation.responses) {
        copy.responses = Object.fromEntries(Object.entries(operation.responses)
          .map(([status, response]) => [status, { ...response, description: "HTTP " + status }]));
      }
      collect(copy);
      (paths[path] ??= {})[method] = copy;
    }
  }
  assert.equal(wanted.size, 0, "missing from the Rust contract: " + [...wanted].join(", "));
  const schemas = {};
  while (refs.length) {
    const ref = refs.pop();
    const name = /^#\/components\/schemas\/([^/]+)$/.exec(ref)?.[1];
    assert.ok(name && Object.hasOwn(rust.components.schemas, name), "unresolved reference " + ref);
    if (Object.hasOwn(schemas, name)) continue;
    schemas[name] = rust.components.schemas[name];
    collect(schemas[name]);
  }
  return {
    components: { schemas },
    info: { title: "Struct CLI Core", version: "1" },
    openapi: rust.openapi,
    paths,
  };
}

// Keep each number as written in the Rust contract, so 60.0 stays 60.0.
export const parse = text => JSON.parse(text, (key, value, context) =>
  typeof value === "number" ? JSON.rawJSON(context.source) : value);

// Sort keys explicitly: JavaScript objects list integer-like keys first.
export function serialize(value, indent = "") {
  if (value === null || typeof value !== "object" || JSON.isRawJSON(value)) return JSON.stringify(value);
  const inner = indent + "  ";
  if (Array.isArray(value)) {
    if (!value.length) return "[]";
    return "[\n" + value.map(v => inner + serialize(v, inner)).join(",\n") + "\n" + indent + "]";
  }
  const keys = Object.keys(value).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  if (!keys.length) return "{}";
  return "{\n" + keys.map(k => inner + JSON.stringify(k) + ": " + serialize(value[k], inner)).join(",\n") + "\n" + indent + "}";
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const rust = parse(await readFile(file("../../crates/struct-api/contract/openapi.json"), "utf8"));
  const ids = JSON.parse(await readFile(file("core-operations.json"), "utf8"));
  await writeFile(file("core.json"), serialize(coreContract(rust, ids)) + "\n");
  console.log("core.json:", ids.length, "operations");
}
