# Observations guard: Next.js smoke check

A throwaway Next.js 16 app that builds with the guard loader, wired by hand and by
`withStruct`, then runs with a stand-in guard runtime. Run it on a Linux VM (it installs
Next.js from npm into a temporary folder), not on a laptop:

```bash
# from the repository root, after `npm --prefix sdks/node run build`
bash sdks/node/scripts/observations-next-smoke/run.sh
```

It first builds the app with webpack and Turbopack without the guard loader, as controls, then
builds it five ways with the loader (webpack, webpack with `resolve.symlinks: false`, Turbopack,
wired by hand with the rule helpers; and webpack and Turbopack wired by `withStruct`, as an app
wires it), starts each build with `fake-runtime.mjs` preloaded, calls the routes and prints:

- the responses of a Node route, an Edge route, the NFT file-reading route (`/api/nft`), the page,
  and a `POST /` invoking the inline `'use server'` Server Action;
- which built files contain the runtime key: client chunks and Edge-only code
  must contain none;
- `.next/server/**/*.nft.json` counts and exact non-generated asset sets against the no-guard
  webpack and Turbopack controls for both `/api/nft` and `/api/nft-edges`; `/api/nft` reads
  `data/sample.txt` through an NFT-traced helper and an ignored path helper while keeping
  `GET` guarded, and no unrelated `extra-files/` may enter its trace;
- the stand-in runtime's log: module registrations and enter/exit pairs. File-level
  (`lib/actions.ts:greetAction`) and inline (`Home.inlineAction`) `'use server'` Server Actions
  must both compile cleanly and capture; Edge helpers and functions declared in `'use client'`
  files must not appear;
- whether an existing broad loader (`loaders/rename-loader.cjs`, which renames
  `oldPlanner`) ran after the guard: the guard symbol stays `oldPlanner`, and the
  route reports `loaderStatus: "loader-ran"`, the literal that loader rewrites;
- that a client component's helper is guarded only in the Node server-rendering
  build (it appears in the runtime log), never in client chunks;
- whether a workspace package reached through a `node_modules` symlink got guards;
- whether an unused `/*#__PURE__*/` call at the top of a guarded module
  (`lib/pure.ts`, calling a function with a side effect) was removed by the
  production minifier, as in the control build: no built file may still hold its
  marker string, while the module still registers.

Then, with the same install:

- `watch/probe.mjs` runs two webpack watch builds with the built loader. With
  `include: ['new-name/**']`, source below a nameless `package.json` takes its
  name from a named ancestor: renaming only that ancestor must rebuild the file
  with guards and the new module ID. A first-party file reached through a
  symlink, outside the app and with no `package.json` above it, passes through:
  creating its first named `package.json` must rebuild it with guards and the
  package-based module ID, with the same function result.
- `loader/probe.mjs` runs fixtures through the built loader: an enum whose
  initializer requires `@temporalio/workflow` must pass through, an ordinary enum
  must keep its guarded function, workflow loads written as template literals or
  wrapped in a TypeScript assertion must pass through with the same source, map
  and metadata (an ordinary package keeps its guards), and destructuring defaults must be named after
  their bindings, return what the original returns (absent and supplied), and
  capture once each after adoption.
- `reload/probe.mjs` (with `--expose-gc`) reloads one transformed CommonJS
  module 20,000 times through a fresh module wrapper, with no runtime, and drops
  each copy: the lazy registry's
  entries and the heap must level off. A runtime then adopts the registry and
  the copy still in use captures exactly once.
- `reload/ownership.mjs` (with `--expose-gc`) checks who keeps what alive: the
  first module (which creates the registry) and a large array it closes over
  are collected once its exports are dropped, the heap returns near its
  baseline, and a later module still in use captures exactly once after
  adoption. Modules with only a generator, or only two functions sharing a
  symbol, keep their skip reasons across GC and behave as written; replacing them
  at the same module IDs with ordinary functions clears those reasons.
- `cycle/probe.mjs` runs two cyclic ES modules through the built transform and
  prints the calls before and after a runtime adopts the lazy registry.

Run the last four on each supported Node version (22 and 24). The temporary
folder printed at the start keeps every build and server log; a Ctrl-C stops
the server too.
