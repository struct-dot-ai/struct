# CLI contracts

The CLI build requires two contracts, `cloud.json` and `core.json`.

This repository generates `core.json` from the Rust OpenAPI document in `crates/struct-api/contract/openapi.json`. `core-operations.json` lists the operation IDs the CLI uses. Run `npm run generate:core` after changing either file, and commit the result. The generator copies each listed operation and every schema it references, keeps numbers as the Rust document writes them, replaces response descriptions with `HTTP <status>` and sorts keys. CI regenerates `core.json` and fails if it differs from the committed file. To change an operation, change the Rust contract and regenerate; do not edit `core.json` by hand.

The external contract sync opens a PR that proposes only `cloud.json`. Correct discrepancies at their source and regenerate.

Run `npm ci --ignore-scripts`, `npm test` and `npm run build` from this directory. The build generates separate TypeScript declarations in `generated/` and checks both with strict TypeScript. The Core subset must agree with the checked-in Rust OpenAPI document, including the referenced schemas and credential requirements. The tests use synthetic documents so they can run before the first sync.

The standalone declarations check the contracts. The executable builds its runtime Axios functions and enums directly from the same JSON with Orval. From the repository root, run the following commands with Node.js 24 to verify the consumer and packed executable as well.

```sh
cd cli
npm ci --ignore-scripts
npm test
npm run test:pack
```

The CLI generates separate modules in `cli/src/generated/`. Keep the two client bindings separate. A matching method and URL can still have a different request, operation ID or authentication requirement. Never retry a failed request against the other server.
