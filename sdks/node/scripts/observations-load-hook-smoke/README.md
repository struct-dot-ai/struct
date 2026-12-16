# Observations load-time entry: compiler smoke check

Runs a small app through `--import @struct-ai/sdk/observations` next to a compiling hook
(esbuild, which the `tsx` dev dependency brings), on the current Node, and compares it with
the compiler alone. Run it on a Linux VM with Node 22.22.3+, 24.13.1+ or 26:

```bash
# from the repository root, after `npm --prefix sdks/node run build`
node sdks/node/scripts/observations-load-hook-smoke/run.mjs
```

The app has:

- named functions in real `.jsx` and `.tsx` files, compiled by the hook with an inline map;
- annotated TypeScript in `.js` files that the hook returns as `module-typescript` or
  `commonjs-typescript` with its own inline map, for Node to strip: the ESM and the strict
  CommonJS file must be guarded, the sloppy CommonJS file must not. This branch appends a
  fixed map rather than composing the incoming one, so when it runs after Struct only its
  thrown message is compared, not the position; esbuild composes, so JSX/TSX positions are;
- precompiled `.mjs` files whose maps point back at TypeScript: two external maps in a
  nested folder with relative `sources` (one through `sourceRoot`), two with absolute
  source paths naming a file with `#` (one through an absolute `sourceRoot`), and one
  inline map;
- deliberate throws, on the guarded line and on later lines, and an uncaught throw at the end;
- a stand-in runtime with only the `enter`/`exit` seam, which adopts every module record
  and turns every slot on.

All runs use `--enable-source-maps`. It runs the compiler alone, then Struct preloaded after
the compiler (Struct sees compiled output), then Struct preloaded before it (Struct sees the
JSX/TSX source). It exits 1 unless each Struct run matches the compiler-only run on values,
error messages, mapped file:line:column of each throw, the uncaught frame and the exit status,
and records exactly one enter and one exit per call listed in `run.mjs`'s `CALLED` table,
using counts collected before the final uncaught throw. `SMOKE_KEEP=1` keeps the temporary app.
