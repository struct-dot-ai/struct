# Check local Observation bindings for Node

This offline experiment predicts which version of an Observation would bind if the
specified modules registered with the current SDK. It reads one named npm package
and one local Node SIL document. No account, draft or network service is required.
It never imports or rewrites the app. It does compile the existing Rust fixture
helper in the SDK checkout and writes temporary compiler inputs and results.

From the repository root, with Node 22.22.3 or 24.13.1 or later, the SDK development
dependencies and Rust installed, try a disposable app and the shared SIL example.

```sh
app=$(mktemp -d)
mkdir "$app/src"
echo '{"name":"@acme/agent","type":"module"}' > "$app/package.json"
echo 'export class Planner { plan(maxSteps: number) { return maxSteps } }' > "$app/src/planner.ts"
(cd sdks/node && node --import tsx scripts/check-observations.ts \
  --file "$PWD/../../contracts/sil/examples/valid/node-functions.json" \
  --root "$app")
```

Look at `planner.plan.started`. The first version reads `args['maxSteps']`
on `Planner.prototype.plan`. It should be compatible. Rename the parameter to
`limit` in the file, including the return statement, and rerun. The candidate
should now have code `parameter_not_found` and list `limit` as an available
parameter. To support both builds, offer a second version of the same Observation
reading `args['limit']`. The old package selects index 0 and the new one selects
index 1. The other targets in the example need their own matching code.

## Inputs and results

- Use absolute paths. The root is the package directory containing package.json.
  The module ID `@acme/agent/src/planner.ts` maps to `src/planner.ts` there.
  Only explicitly named files are inspected. For a monorepo, check each app
  against its own document and root.
- Use a validated Node SIL 0.1.0 JSON document. Include the Observations to check
  in `observations`, each with its `id`, `description` and one or more ordered
  `versions` containing `definition`. Retirement schedules are unsupported.
  The helper compiles each definition independently. It does not validate the
  document as a whole or resolve published versions, drafts or overlays.
- Read `status` first. `compatible` selects the first version. `fallback` selects
  a later one. `incompatible` means the SDK rejected the available candidates.
  `stopped` indicates a disabled Observation. `unknown` means the evidence is
  incomplete, even if a provisional `selectedIndex` is visible. Indexes start
  at zero. A null parameter slot means no simple name is available there.
- The exit status indicates whether the experiment ran. Findings are informational.
  Repeat with the same document against two checkouts to see what changed.
- Use unbundled first-party files before guard insertion. The script uses the SDK
  transform's source defaults for TypeScript and its post-build format inference
  for plain JS. It does not reproduce build plugins or follow source maps.
  Missing modules or symbols, detected bundles, links, nested packages and
  previously transformed files lack enough evidence. Even a compatible prediction
  cannot prove the module is loaded, the requested values exist or a signal is
  delivered. Exercise a real request and verify the captured fields after rollout.
