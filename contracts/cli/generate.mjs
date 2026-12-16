import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import openapiTS, { astToString } from "openapi-typescript";

const read = async file => JSON.parse(await readFile(new URL(file, import.meta.url), "utf8"));

// Compare the wire shape, including request, response, credential and status.
// Keep property names such as "title" even though we strip descriptive titles.
function wire(node) {
  if (Array.isArray(node)) return node.map(wire);
  if (node === null || typeof node !== "object") return node;
  const out = Object.create(null);
  for (const [key, value] of Object.entries(node)) {
    if (["title", "description", "example", "examples", "tags", "summary", "servers"].includes(key)) continue;
    if (["properties", "content", "responses", "headers"].includes(key)) {
      out[key] = Object.fromEntries(Object.entries(value).map(([k, v]) => [k, wire(v)]));
    } else if (["default", "enum", "const"].includes(key)) {
      out[key] = value;
    } else {
      out[key] = wire(value);
    }
  }
  return out;
}

export function validate(kind, doc, rust) {
  assert.equal(doc.openapi, "3.1.0");
  assert.ok(!doc.servers && ["cloud", "core"].includes(kind));
  const schemas = doc.components.schemas;
  const ids = new Set();
  // The generator must never fetch remote references while compiling a PR.
  JSON.stringify(doc, (key, value) => {
    if (key === "$ref") {
      const name = /^#\/components\/schemas\/([^/]+)$/.exec(value)?.[1];
      assert.ok(name && Object.hasOwn(schemas, name), "unresolved or external reference");
    }
    if (["$dynamicRef", "$id", "$schema"].includes(key)) throw Error("unexpected reference scope");
    return value;
  });
  for (const [path, item] of Object.entries(doc.paths)) {
    for (const [method, operation] of Object.entries(item)) {
      const id = operation.operationId;
      assert.ok(id && !ids.has(id), "missing or duplicate operationId");
      ids.add(id);
      if (kind === "core") {
        assert.equal(operation["x-struct-status"], "first_release");
        assert.ok(operation["x-struct-credential"]);
        assert.deepEqual(wire(operation), wire(rust.paths[path]?.[method]), "Rust operation drift at " + id);
      } else {
        assert.ok(["read", "write", "admin", "public"].includes(operation["x-struct-access"]));
      }
    }
  }
  assert.ok(ids.size > 0, "empty contract");
  if (kind === "core") {
    for (const [name, schema] of Object.entries(schemas)) {
      assert.deepEqual(wire(schema), wire(rust.components.schemas[name]), "Rust schema drift at " + name);
    }
  }
  return ids.size;
}

export async function compile(kind, doc, rust) {
  const count = validate(kind, doc, rust);
  const types = astToString(await openapiTS(doc, { alphabetize: true }));
  console.log(kind, count, "operations");
  return types;
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const rust = await read("../../crates/struct-api/contract/openapi.json");
  const results = [];
  for (const kind of ["core", "cloud"]) {
    results.push([kind, await compile(kind, await read(kind + ".json"), rust)]);
  }
  await mkdir(new URL("generated/", import.meta.url), { recursive: true });
  for (const [kind, types] of results) {
    await writeFile(new URL("generated/" + kind + ".d.ts", import.meta.url), types);
  }
}
