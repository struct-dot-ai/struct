import assert from "node:assert/strict";
import test from "node:test";
import { compile, validate } from "./generate.mjs";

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
