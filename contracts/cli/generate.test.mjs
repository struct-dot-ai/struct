import assert from "node:assert/strict";
import test from "node:test";
import { compile, validate } from "./generate.mjs";
import { coreContract, parse, serialize } from "./generate-core.mjs";

function sample() {
  return {
    openapi: "3.1.0",
    info: { title: "Example", version: "1" },
    paths: { "/items": { get: {
      operationId: "listItems",
      "x-struct-status": "first_release",
      "x-struct-credential": "read",
      responses: { 200: { description: "OK", content: {
        "application/json": { schema: { $ref: "#/components/schemas/Item" } },
      } } },
    } } },
    components: { schemas: { Item: { type: "object", properties: { title: { type: "string" } } } } },
  };
}

test("separate targets allow distinct operations on the same route", async () => {
  const cloud = sample();
  const op = cloud.paths["/items"].get;
  delete op["x-struct-status"];
  delete op["x-struct-credential"];
  op["x-struct-access"] = "admin";
  op.operationId = "listAllItems";
  assert.match(await compile("cloud", cloud), /listAllItems/);
  assert.match(await compile("core", sample(), sample()), /listItems/);
});

test("ignore documentation edits while retaining fields named title", () => {
  const rust = sample();
  rust.components.schemas.Item.title = "My Item";
  assert.equal(validate("core", sample(), rust), 1);
  rust.components.schemas.Item.properties.title.type = "integer";
  assert.throws(() => validate("core", sample(), rust), /schema drift/);
});

test("credential and availability drift require review", () => {
  const rust = sample();
  rust.paths["/items"].get["x-struct-credential"] = "admin";
  assert.throws(() => validate("core", sample(), rust), /operation drift/);
  rust.paths["/items"].get["x-struct-status"] = "later";
  assert.throws(() => validate("core", rust, rust));
});

test("reject external and missing references before generation", () => {
  for (const ref of ["https://example.com/other.json", "#/components/schemas/Other"]) {
    const doc = sample();
    doc.components.schemas.Item = { $ref: ref };
    assert.throws(() => validate("core", doc, doc), /reference/);
  }
});

test("reject duplicate IDs", () => {
  const doc = sample();
  doc.paths["/other"] = doc.paths["/items"];
  assert.throws(() => validate("core", doc, doc), /duplicate/);
});

test("core subset keeps listed operations, reachable schemas and number text", () => {
  const base = sample();
  base.servers = [{ url: "/api" }];
  base.paths["/items"].post = { operationId: "createItem", responses: { 201: { description: "Created" } } };
  base.components.schemas.Item.properties.child = { $ref: "#/components/schemas/Child" };
  base.components.schemas.Child = { type: "string" };
  base.components.schemas.Unused = { type: "string" };
  const text = JSON.stringify(base).replace('"type":"object"', '"type":"object","maxProperties":10.0');
  const rust = parse(text);
  const core = coreContract(rust, ["listItems"]);
  assert.deepEqual(Object.keys(core.paths["/items"]), ["get"]);
  assert.deepEqual(Object.keys(core.components.schemas).sort(), ["Child", "Item"]);
  assert.equal(core.paths["/items"].get.responses[200].description, "HTTP 200");
  assert.equal(rust.paths["/items"].get.responses[200].description, "OK");
  assert.ok(!core.servers);
  assert.match(serialize(core), /"maxProperties": 10\.0,/);
  assert.equal(validate("core", JSON.parse(serialize(core)), JSON.parse(text)), 1);
});

test("core subset rejects IDs missing from the Rust contract", () => {
  assert.throws(() => coreContract(sample(), ["listItems", "deleteItem"]), /missing.*deleteItem/);
  assert.throws(() => coreContract(sample(), ["listItems", "listItems"]), /duplicate/);
});

test("core subset rejects a missing response schema", () => {
  const rust = sample();
  delete rust.components.schemas.Item;
  assert.throws(() => coreContract(rust, ["listItems"]), {
    message: "unresolved reference #/components/schemas/Item",
  });
});

test("core subset rejects missing and external references within a schema", () => {
  for (const ref of ["#/components/schemas/Child", "https://example.com/child.json"]) {
    const rust = sample();
    rust.components.schemas.Item.properties.child = { $ref: ref };
    assert.throws(() => coreContract(rust, ["listItems"]), {
      message: "unresolved reference " + ref,
    });
  }
});
