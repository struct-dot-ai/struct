# CLI contracts

The contract sync opens a PR with two generated inputs, `cloud.json` and `core.json`. Review these together. Correct discrepancies upstream and regenerate the pair. The CLI build requires both inputs.

Run `npm ci --ignore-scripts`, `npm test` and `npm run build` from this directory. The build generates separate TypeScript declarations in `generated/` and checks both with strict TypeScript. The Core subset must agree with the checked-in Rust OpenAPI document, including the referenced schemas and credential requirements. The tests use synthetic documents so they can run before the first sync.

The standalone declarations check the contracts. The executable builds its runtime Axios functions and enums directly from the same JSON with Orval. From the repository root, run the following commands with Node.js 24 to verify the consumer and packed executable as well.

```sh
cd cli
npm ci --ignore-scripts
npm test
npm run test:pack
```

The CLI generates separate modules in `cli/src/generated/`. Keep the two client bindings separate. A matching method and URL can still have a different request, operation ID or authentication requirement. Never retry a failed request against the other server.
