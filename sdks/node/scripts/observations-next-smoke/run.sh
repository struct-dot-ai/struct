#!/usr/bin/env bash
# Next.js smoke check for the Observations guard loader. See README.md.
# Needs: the SDK built (dist/), network access to npm, Node 22+ on PATH, curl.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
SDK="$(cd "$HERE/../.." && pwd)"
APP="$(mktemp -d "${TMPDIR:-/tmp}/observations-next-smoke.XXXXXX")"
LOG="$APP/calls.log"
PORT="${SMOKE_PORT:-3123}"
RUNTIME_KEY='struct.observations.runtime/1'
SERVER=""
FAILED=0

# Stop the server's whole process group on any exit, including Ctrl-C. The
# temporary folder stays, with its logs, as evidence.
stop_server() {
  if [ -n "$SERVER" ]; then
    kill -- "-$SERVER" 2>/dev/null
    wait "$SERVER" 2>/dev/null
    SERVER=""
  fi
}
trap stop_server EXIT
trap 'stop_server; exit 130' INT TERM

cp -r "$HERE"/app "$HERE"/lib "$HERE"/loaders "$HERE"/workspace "$HERE"/next.config.mjs "$HERE"/fake-runtime.mjs "$APP"/
node -e '
const fs = require("node:fs");
const count = 1025;
const decls = Array.from({ length: count }, (_, i) => `a${i}: any`).join(", ");
const shifts = Array.from({ length: count - 1 }, (_, i) => `a${i} = a${i + 1};`).join(" ");
const src = [
  "import fs from \"node:fs\";",
  `let ${decls};`,
  `export function setupExhausted(): void { ${shifts} a${count - 1} = fs; }`,
  `for (let step = 0; step < ${count}; step++) setupExhausted();`,
  "export function loadExhausted(filePath: string): string { return a0.readFileSync(filePath, \"utf8\").trim(); }",
  "export function exhaustedSibling(): string { return \"exhausted-sibling-ok\"; }",
  "",
].join("\n");
fs.writeFileSync(process.argv[1], src);
' "$APP/lib/nft-exhausted.ts"
mkdir -p "$APP/data" "$APP/extra-files"
echo "nft-ok" >"$APP/data/sample.txt"
for i in $(seq 1 30); do echo "extra $i" >"$APP/extra-files/file-$i.txt"; done
cat >"$APP/package.json" <<JSON
{
  "name": "smoke-app",
  "private": true,
  "version": "0.0.0",
  "dependencies": {
    "@smoke/shared": "file:./workspace/shared",
    "@struct-ai/sdk": "file:$SDK",
    "next": "16",
    "react": "19",
    "react-dom": "19",
    "webpack": "5"
  }
}
JSON
cd "$APP" || exit 1
npm install --no-audit --no-fund --loglevel=error >"$APP/install.log" 2>&1 || {
  tail -20 "$APP/install.log"
  exit 1
}
echo "app and logs: $APP"
echo "node $(node --version), next $(node -p 'require("next/package.json").version')"
echo "workspace link: node_modules/@smoke/shared -> $(readlink node_modules/@smoke/shared)"

files_with() { grep -rlF "$1" "$2" 2>/dev/null | sort; }

nft_stats() {
  node -e '
const fs = require("node:fs");
const path = require("node:path");
function walk(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, out);
    else if (entry.name.endsWith(".nft.json")) out.push(full);
  }
  return out;
}
const nftFiles = walk(".next/server");
let totalEntries = 0;
for (const file of nftFiles) {
  const data = JSON.parse(fs.readFileSync(file, "utf8"));
  totalEntries += Array.isArray(data.files) ? data.files.length : 0;
}
const routeNft = JSON.parse(fs.readFileSync(".next/server/app/api/nft/route.js.nft.json", "utf8"));
const routeCount = routeNft.files.length;
const extraLeaked = routeNft.files.filter((f) => f.includes("extra-files")).length;
const dataIncluded = routeNft.files.filter((f) => f.includes("data/sample.txt")).length;
console.log(`${nftFiles.length} ${totalEntries} ${routeCount} ${extraLeaked} ${dataIncluded}`);
'
}

nft_assets() {
  node -e '
const fs = require("node:fs");
const path = require("node:path");
const nftPath = process.argv[1];
const routeNft = JSON.parse(fs.readFileSync(nftPath, "utf8"));
const baseDir = path.dirname(path.resolve(nftPath));
const rootDir = process.cwd();
const assets = routeNft.files
  .map((f) => path.relative(rootDir, path.resolve(baseDir, f)).split(path.sep).join("/"))
  .filter((rel) => !rel.startsWith(".next/"))
  .sort();
console.log(JSON.stringify([...new Set(assets)]));
' "$1"
}

compare_nft_assets() {
  local base_file="$1"
  local manifest="$2"
  local label="$3"
  node -e '
const fs = require("node:fs");
const expected = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
const actualList = JSON.parse(process.argv[2]);
const actual = new Set(actualList);
const missing = expected.filter((a) => !actual.has(a));
const extraNew = actualList.filter((a) => !expected.includes(a));
console.log(`  asset membership ${process.argv[3]}: control=${expected.length} guarded=${actualList.length} missing=${missing.length} new_assets=${extraNew.length}`);
if (missing.length > 0) { console.error("  MISSING NFT ASSETS:", missing); process.exit(1); }
if (extraNew.length > 0) { console.error("  NEW NFT ASSETS:", extraNew); process.exit(1); }
' "$base_file" "$(nft_assets "$manifest")" "$label"
}

NFT_ROUTE_MANIFEST=".next/server/app/api/nft/route.js.nft.json"
NFT_EDGES_MANIFEST=".next/server/app/api/nft-edges/route.js.nft.json"
BASE_WEBPACK_NFT_ROUTE=""
BASE_TURBOPACK_NFT_ROUTE=""
BASE_TURBOPACK_NFT_TOTAL=""
BASE_WEBPACK_ASSETS="$APP/base-webpack-nft-assets.json"
BASE_TURBOPACK_ASSETS="$APP/base-turbopack-nft-assets.json"
BASE_WEBPACK_EDGES_ASSETS="$APP/base-webpack-edges-assets.json"
BASE_TURBOPACK_EDGES_ASSETS="$APP/base-turbopack-edges-assets.json"

for variant in webpack-no-guards turbopack-no-guards webpack webpack-no-symlinks turbopack webpack-with-struct turbopack-with-struct; do
  echo
  echo "=== $variant"
  rm -rf .next "$LOG"
  flag=--webpack
  case "$variant" in turbopack*) flag=--turbopack ;; esac
  with_struct=0
  case "$variant" in *-with-struct) with_struct=1 ;; esac
  symlinks=true
  [ "$variant" = webpack-no-symlinks ] && symlinks=false
  no_guards=0
  case "$variant" in *-no-guards) no_guards=1 ;; esac
  if ! STRUCT_SDK_DIR="$SDK" SMOKE_SYMLINKS="$symlinks" SMOKE_WITH_STRUCT="$with_struct" SMOKE_NO_GUARDS="$no_guards" \
    npx next build "$flag" >"$APP/build-$variant.log" 2>&1; then
    echo "BUILD FAILED"
    tail -30 "$APP/build-$variant.log"
    FAILED=1
    continue
  fi
  # Counts that must be zero fail the run; every count is still printed.
  expect_zero() {
    echo "$1: $2"
    if [ "$2" != 0 ]; then
      echo "  EXPECTED 0"
      FAILED=1
    fi
  }
  expect_zero "client files with the runtime key" "$(files_with "$RUNTIME_KEY" .next/static | wc -l)"
  edge_files=$(files_with edge-only-probe-7f3a .next)
  echo "files with Edge-only code: $(echo "$edge_files" | grep -c .)"
  expect_zero "  of those, with the runtime key" \
    "$(for f in $edge_files; do grep -lF "$RUNTIME_KEY" "$f"; done | grep -c .)"
  # Built output only: source maps and the build cache keep the original text.
  pure_left=$( (files_with pure-call-probe-55aa .next/server; files_with pure-call-probe-55aa .next/static) | grep -vc '\.map$')
  expect_zero "built files still holding the unused pure call" "$pure_left"
  read -r nft_manifests nft_total nft_route nft_extra nft_data < <(nft_stats)
  echo "NFT traces: manifests=$nft_manifests total_files=$nft_total nft_route_files=$nft_route extra_leaked=$nft_extra data_included=$nft_data"
  expect_zero "  extra-files leaked into /api/nft trace" "$nft_extra"
  if [ "$flag" = --turbopack ] && [ "$nft_data" -lt 1 ]; then
    echo "  EXPECTED data/sample.txt in /api/nft trace"
    FAILED=1
  fi
  if [ "$variant" = webpack-no-guards ]; then
    BASE_WEBPACK_NFT_ROUTE="$nft_route"
    nft_assets "$NFT_ROUTE_MANIFEST" >"$BASE_WEBPACK_ASSETS"
    nft_assets "$NFT_EDGES_MANIFEST" >"$BASE_WEBPACK_EDGES_ASSETS"
  elif [ "$variant" = turbopack-no-guards ]; then
    BASE_TURBOPACK_NFT_ROUTE="$nft_route"
    BASE_TURBOPACK_NFT_TOTAL="$nft_total"
    nft_assets "$NFT_ROUTE_MANIFEST" >"$BASE_TURBOPACK_ASSETS"
    nft_assets "$NFT_EDGES_MANIFEST" >"$BASE_TURBOPACK_EDGES_ASSETS"
  elif [ "$flag" = --turbopack ] && [ -n "$BASE_TURBOPACK_NFT_ROUTE" ]; then
    if [ "$nft_route" -gt "$((BASE_TURBOPACK_NFT_ROUTE + 5))" ] || [ "$nft_total" -gt "$((BASE_TURBOPACK_NFT_TOTAL + 20))" ]; then
      echo "  NFT REGRESSION: expected route <= $((BASE_TURBOPACK_NFT_ROUTE + 5)) (base $BASE_TURBOPACK_NFT_ROUTE), total <= $((BASE_TURBOPACK_NFT_TOTAL + 20)) (base $BASE_TURBOPACK_NFT_TOTAL)"
      FAILED=1
    fi
    compare_nft_assets "$BASE_TURBOPACK_ASSETS" "$NFT_ROUTE_MANIFEST" "/api/nft" || FAILED=1
    compare_nft_assets "$BASE_TURBOPACK_EDGES_ASSETS" "$NFT_EDGES_MANIFEST" "/api/nft-edges" || FAILED=1
  elif [ "$flag" = --webpack ] && [ -n "$BASE_WEBPACK_NFT_ROUTE" ]; then
    if [ "$nft_route" -gt "$((BASE_WEBPACK_NFT_ROUTE + 5))" ]; then
      echo "  NFT REGRESSION: expected route <= $((BASE_WEBPACK_NFT_ROUTE + 5)) (base $BASE_WEBPACK_NFT_ROUTE)"
      FAILED=1
    fi
    compare_nft_assets "$BASE_WEBPACK_ASSETS" "$NFT_ROUTE_MANIFEST" "/api/nft" || FAILED=1
    compare_nft_assets "$BASE_WEBPACK_EDGES_ASSETS" "$NFT_EDGES_MANIFEST" "/api/nft-edges" || FAILED=1
  fi
  if [ "$no_guards" = 1 ]; then
    # The control: the same app without the guard loader.
    expect_zero "server files with the runtime key" "$(files_with "$RUNTIME_KEY" .next/server | wc -l)"
    continue
  fi
  if curl -s -o /dev/null "localhost:$PORT/"; then
    echo "PORT $PORT IS ALREADY IN USE; set SMOKE_PORT"
    exit 1
  fi
  # Its own process group, so stopping it stops next-server too.
  STRUCT_FAKE_LOG="$LOG" NODE_OPTIONS="--import $APP/fake-runtime.mjs" \
    setsid npx next start -p "$PORT" >"$APP/start-$variant.log" 2>&1 &
  SERVER=$!
  ready=0
  for _ in $(seq 1 60); do
    if curl -sf "localhost:$PORT/api/run" >/dev/null 2>&1; then
      ready=1
      break
    fi
    sleep 0.5
  done
  if [ "$ready" != 1 ]; then
    echo "SERVER NOT READY within 30 s; see $APP/start-$variant.log"
    FAILED=1
  fi
  touch "$LOG"
  before=$(wc -l <"$LOG")
  home_html=""
  nft_body=""
  edges_body=""
  # Each request must succeed with HTTP 2xx; the body is printed either way.
  for route in /api/run /api/edge /api/nft /api/nft-edges /; do
    body=$(curl -s -w '\n%{http_code}' "localhost:$PORT$route")
    status=${body##*$'\n'}
    body=${body%$'\n'*}
    if [ "$route" = / ]; then
      home_html="$body"
      body="(page)"
    elif [ "$route" = /api/nft ]; then
      nft_body="$body"
    elif [ "$route" = /api/nft-edges ]; then
      edges_body="$body"
    fi
    printf 'GET %-14s -> HTTP %s %s\n' "$route" "$status" "$body"
    case "$status" in 2??) ;; *) FAILED=1 ;; esac
  done
  if ! node -e '
const nft = JSON.parse(process.argv[1]);
if (nft.text !== "nft-ok") {
  console.error(`MISMATCH /api/nft.text: ${JSON.stringify(nft.text)}`);
  process.exit(1);
}
const data = JSON.parse(process.argv[2]);
const expected = {
  lateAlias: "nft-ok",
  hoistedNested: "nft-ok",
  conditionalMock: "mock-ok",
  conditionalReal: "nft-ok",
  shadowClass: "safe-class-join",
  esmCreateRequireText: "nft-ok",
  esmCreateRequireResolved: "node:fs",
  branchUnionBase: "sample.txt",
  branchUnionText: "nft-ok",
  uncalledWriterText: "nft-ok",
  precollectShadowText: "nft-ok",
  staticConst: "s-const",
  staticVar: "s-var",
  cjsCollisionText: "nft-ok",
  logicalNullishReal: "nft-ok",
  logicalNullishMock: "mock-ok",
  logicalOrReal: "nft-ok",
  logicalOrMock: "mock-ok",
  deferredAfterNull: "nft-ok",
  doWhileTwoIter: "nft-ok",
  seqAlias: "nft-ok",
  seqDirect: "nft-ok",
  namedDefault: "nft-ok",
  dynamicDefault: "nft-ok",
  localDefaultControl: "mock-ok",
  nullishExprNull: "nft-ok",
  nullishExprMock: "mock-ok",
  assignExpr: "nft-ok",
  whileCondBackedge: true,
  forCondBackedge: 2,
  condFutureWrite: "nft-ok",
  siblingOrder: "nft-ok",
  seqInitSideEffect: "nft-ok",
  forOfNonBlock: "nft-ok",
  forInNonBlock: "nft-ok",
  doChain: "nft-ok",
  whileChain: "nft-ok",
  forChain: "nft-ok",
  nestedDestructureDecl: "nft-ok",
  nestedDestructureAssign: "nft-ok",
  nestedDestructureParamReal: "nft-ok",
  nestedDestructureParamMock: "nested-mock-ok",
  chainedSiblingLateDep: "nft-ok",
  staticBlockFuture: "nft-ok",
  catchVarShadow: "nft-ok",
  catchDestructuredVarShadow: "nft-ok",
  quotedKey: "nft-ok",
  quotedMock: "mock-ok",
  declDefaultAfterRhs: "nft-ok",
  receiverSideEffect: "nft-ok",
  deferredLocal: "nft-ok",
  deferredParamDefault: "nft-ok",
  deferredNested: "nft-ok",
  classSelfPath: "c-self",
  doBreak: "nft-ok",
  lexicalForOfShadow: "mock-ok",
  enumShadowPath: 99,
  nineLinkChain: "nft-ok",
  catchDefaultBeforeBodyShadow: "data/sample.txt",
  splitParamVarMock: "mock-ok",
  splitParamVarReal: "nft-ok",
  condProcessMock: "mock-cwd",
  condRequireMock: "mock-req",
  shadowedCondProcess: "shadow-cwd",
  shadowedCondRequire: "shadow-req",
  shadowedMixedDestructure: "shadow-mix-cwd:shadow-mix-req",
  exhaustedReader: "nft-ok",
  exhaustedSibling: "exhausted-sibling-ok",
  forOfPatternKey: 7,
  reassignedClassDecl: "mock",
  classDeclSibling: "class-decl-sibling-ok",
  wrappedGlobalThisDirect: "nft-ok",
  wrappedGlobalThisAlias: "nft-ok",
  shadowedWrappedGlobalThis: "shadow-global-cwd",
  importedProcessDefault: "nft-ok",
  importedProcessNs: "nft-ok",
  importedProcessNamed: "nft-ok",
  requiredProcess: "nft-ok",
  shadowedImportedProcess: "shadow-imported-proc",
  shadowedSeqCreateRequire: "shadow-seq-req",
  deepSelfFactory: true,
  restParamDefault: "nft-ok",
  restParamDestructured: "nft-ok",
  restParamShadow: "shadow-rest-cwd",
  condInitFs: "nft-ok",
  condInitPath: "sample.txt",
  whileVarFs: "nft-ok",
  whileVarPath: "sample.txt",
  switchVarFs: "nft-ok",
  switchVarPath: "sample.txt",
  tryCatchFs: "nft-ok",
  tryCatchPath: "sample.txt",
  finallyMock: "mock-ok",
  paramDefaultReal: "nft-ok",
  paramDefaultMock: "mock-ok",
  ignoredNamespace: "data",
  doWhileText: "nft-ok",
  nestedParamReal: "nft-ok",
  nestedParamMock: "async-mock-ok",
  objDefaultReal: "nft-ok",
  objDefaultMock: "mock-ok",
  intermediateThrowFs: "nft-ok",
  intermediateThrowPath: "sample.txt",
  intermediateFinallyMock: "mock-ok",
  nsPing: "ns-ping",
  nsArr: "ns-arr",
  definiteVarMock: "mock-ok",
  laterParamMock: "mock-cwd",
  laterParamFs: "nft-ok",
  ignoredDefault: "ignored-default-ok",
  ignoredMixin: "ignored-mixin-ok",
  edgeSibling: "edge-sibling-ok",
};
for (const [k, v] of Object.entries(expected)) {
  if (data[k] !== v) {
    console.error(`MISMATCH /api/nft-edges.${k}: expected ${JSON.stringify(v)}, got ${JSON.stringify(data[k])}`);
    process.exit(1);
  }
}
if (typeof data.resolvedDirect !== "string" || !data.resolvedDirect.endsWith("/data/sample.txt")) {
  console.error(`MISMATCH /api/nft-edges.resolvedDirect: ${JSON.stringify(data.resolvedDirect)}`);
  process.exit(1);
}
if (typeof data.condProcessReal !== "string" || data.condProcessReal.length === 0) {
  console.error(`MISMATCH /api/nft-edges.condProcessReal: ${JSON.stringify(data.condProcessReal)}`);
  process.exit(1);
}
if (typeof data.logicalProcessReal !== "string" || data.logicalProcessReal.length === 0) {
  console.error(`MISMATCH /api/nft-edges.logicalProcessReal: ${JSON.stringify(data.logicalProcessReal)}`);
  process.exit(1);
}
if (typeof data.condRequireReal !== "string" || !data.condRequireReal.endsWith("/data/sample.txt")) {
  console.error(`MISMATCH /api/nft-edges.condRequireReal: ${JSON.stringify(data.condRequireReal)}`);
  process.exit(1);
}
for (const key of ["mixedDeclProcFs", "mixedAssignProcFs"]) {
  if (typeof data[key] !== "string" || data[key].length === 0) {
    console.error(`MISMATCH /api/nft-edges.${key}: ${JSON.stringify(data[key])}`);
    process.exit(1);
  }
}
for (const key of ["mixedDeclReqFs", "mixedAssignReqFs", "mixedDeclProcReq", "mixedAssignProcReq", "seqCreateRequireResolved"]) {
  if (typeof data[key] !== "string" || !data[key].endsWith("/data/sample.txt")) {
    console.error(`MISMATCH /api/nft-edges.${key}: ${JSON.stringify(data[key])}`);
    process.exit(1);
  }
}
' "$nft_body" "$edges_body"; then
    FAILED=1
  fi
  # Invoke the inline 'use server' Server Action rendered on / and verify HTTP 2xx.
  action_status=$(node -e '
const html = process.argv[1];
const port = process.argv[2];
const inputs = [...html.matchAll(/<input type="hidden" name="([^"]+)"(?: value="([^"]*)")?\/>/g)]
  .map(([, n, v]) => [n, (v ?? "").replace(/&quot;/g, "\"")]);
if (inputs.length === 0) { console.log("000"); process.exit(0); }
const fd = new FormData();
for (const [k, v] of inputs) fd.append(k, v);
fd.append("name", "smoke-inline");
fetch(`http://localhost:${port}/`, { method: "POST", body: fd })
  .then((r) => console.log(String(r.status)))
  .catch(() => console.log("000"));
' "$home_html" "$PORT")
  printf 'POST %-8s -> HTTP %s (inline Server Action)\n' "/" "$action_status"
  case "$action_status" in 2??) ;; *) FAILED=1 ;; esac
  stop_server
  for _ in $(seq 1 20); do curl -s -o /dev/null "localhost:$PORT/" || break; sleep 0.5; done
  echo "--- stand-in runtime: calls during those requests"
  tail -n +"$((before + 1))" "$LOG" | grep -v '"type":"module"' | sort | uniq -c
  echo "--- stand-in runtime: module registrations"
  grep '"type":"module"' "$LOG" | sort -u
  # Verify Server Actions, /api/nft, and /api/nft-edges registrations plus full enter+exit call coverage.
  if ! node -e '
const fs = require("node:fs");
const lines = fs.readFileSync(process.argv[1], "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
const modules = new Map();
const enters = new Set();
const exits = new Set();
const modEnters = new Set();
const modExits = new Set();
for (const entry of lines) {
  if (entry.type === "module") modules.set(entry.moduleId, entry);
  else if (entry.type === "enter") {
    enters.add(entry.symbol);
    modEnters.add(`${entry.moduleId}::${entry.symbol}`);
  } else if (entry.type === "exit") {
    exits.add(entry.symbol);
    modExits.add(`${entry.moduleId}::${entry.symbol}`);
  }
}
let ok = true;
const fail = (msg) => { console.error("  " + msg); ok = false; };

const nftMod = modules.get("smoke-app/app/api/nft/route.ts");
const expectedNftSites = ["GET"];
const expectedNftSkipped = ["customDataDir:ignored", "dataDir:file_tracing", "readSample:file_tracing"];
if (
  !nftMod ||
  JSON.stringify(nftMod.sites) !== JSON.stringify(expectedNftSites) ||
  JSON.stringify(nftMod.skipped) !== JSON.stringify(expectedNftSkipped)
) {
  fail("EXPECTED /api/nft route to guard GET and skip customDataDir (ignored), dataDir and readSample (file_tracing)");
}

const edgesMod = modules.get("smoke-app/lib/nft-edge-cases.ts");
const expectedEdgeSkips = [
  "loadViaLateAlias:file_tracing",
  "loadViaHoistedNested.read:file_tracing",
  "loadConditional:file_tracing",
  "genuinePathSibling:file_tracing",
  "loadViaEsmCreateRequire:file_tracing",
  "loadBranchUnion:file_tracing",
  "loadAfterUncalledWriter:file_tracing",
  "loadPrecollectShadow.read:file_tracing",
  "loadConditionalInit:file_tracing",
  "loadWhileVar:file_tracing",
  "loadSwitchVar:file_tracing",
  "loadTryCatch:file_tracing",
  "loadFinallyOverwrite:file_tracing",
  "resolveDirect:file_tracing",
  "loadParamDefault:file_tracing",
  "loadDoWhile:file_tracing",
  "loadNestedParamDefault:file_tracing",
  "loadObjDefault:file_tracing",
  "loadIntermediateThrow:file_tracing",
  "loadIntermediateFinallyOverwrite:file_tracing",
  "loadDefiniteVarMock:file_tracing",
  "loadLaterParamFs.callback:file_tracing",
  "loadLogicalAssign:file_tracing",
  "loadLogicalOr:file_tracing",
  "loadDeferredAfterNull:file_tracing",
  "loadDoWhileTwoIter:file_tracing",
  "loadSeqAlias:file_tracing",
  "loadSeqDirect:file_tracing",
  "loadNamedDefault:file_tracing",
  "loadDynamicDefault:file_tracing",
  "loadNullishExpr:file_tracing",
  "loadAssignExpr:file_tracing",
  "loadWhileCondBackedge:file_tracing",
  "loadForCondBackedge:file_tracing",
  "loadCondFutureWrite:file_tracing",
  "loadSiblingOrder:file_tracing",
  "loadSeqInitSideEffect:file_tracing",
  "loadForOfNonBlock:file_tracing",
  "loadForInNonBlock:file_tracing",
  "loadDoChain:file_tracing",
  "loadWhileChain:file_tracing",
  "loadForChain:file_tracing",
  "loadNestedDestructureDecl:file_tracing",
  "loadNestedDestructureAssign:file_tracing",
  "loadNestedDestructureParam:file_tracing",
  "loadChainedSiblingLateDep:file_tracing",
  "loadStaticBlockFuture:file_tracing",
  "loadCatchVarShadow:file_tracing",
  "loadCatchDestructuredVarShadow:file_tracing",
  "loadQuotedKey:file_tracing",
  "loadDeclDefaultAfterRhs:file_tracing",
  "loadReceiverSideEffect:file_tracing",
  "loadDeferredLocal:file_tracing",
  "loadDeferredParamDefault:file_tracing",
  "loadDeferredNested:file_tracing",
  "loadDoBreak:file_tracing",
  "loadNineLinkChain:file_tracing",
  "loadCatchDefaultBeforeBodyShadow:file_tracing",
  "loadSplitParamVarReal:file_tracing",
  "loadCondProcess:file_tracing",
  "loadLogicalProcess:file_tracing",
  "loadCondRequire:file_tracing",
  "loadMixedDeclProcFs:file_tracing",
  "loadMixedAssignProcFs:file_tracing",
  "loadMixedDeclReqFs:file_tracing",
  "loadMixedAssignReqFs:file_tracing",
  "loadMixedDeclProcReq:file_tracing",
  "loadMixedAssignProcReq:file_tracing",
  "wrappedGlobalThisCwdDirect:file_tracing",
  "wrappedGlobalThisCwdAlias:file_tracing",
  "importedProcessDefaultCwd:file_tracing",
  "importedProcessNsCwd:file_tracing",
  "importedProcessNamedCwd:file_tracing",
  "requiredProcessCwd:file_tracing",
  "resolveSeqCreateRequire:file_tracing",
  "restParamDefaultCwd:file_tracing",
  "restParamDestructuredCwd:file_tracing",
  "IgnoredHelpers.dir:ignored",
  "ignoredDefault:ignored",
  "buildMixinResult.helper:ignored",
];
if (!edgesMod) {
  fail("EXPECTED smoke-app/lib/nft-edge-cases.ts module registration");
} else {
  const skipSet = new Set(edgesMod.skipped || []);
  for (const s of expectedEdgeSkips) {
    if (!skipSet.has(s)) fail(`EXPECTED nft-edge-cases.ts skip ${s}`);
  }
}

const cjsMod = modules.get("smoke-app/lib/nft-cjs-edge.cjs");
if (!cjsMod || !(cjsMod.skipped || []).includes("loadCjsCollision:file_tracing")) {
  fail("EXPECTED nft-cjs-edge.cjs to register loadCjsCollision:file_tracing");
}

const exhaustedMod = modules.get("smoke-app/lib/nft-exhausted.ts");
const expectedExhaustedSkips = [
  "setupExhausted:file_tracing",
  "loadExhausted:file_tracing",
  "exhaustedSibling:file_tracing",
];
if (!exhaustedMod || (exhaustedMod.sites || []).length !== 0) {
  fail("EXPECTED smoke-app/lib/nft-exhausted.ts to guard zero sites on budget exhaustion");
} else {
  const skipSet = new Set(exhaustedMod.skipped || []);
  for (const s of expectedExhaustedSkips) {
    if (!skipSet.has(s)) fail(`EXPECTED nft-exhausted.ts skip ${s}`);
  }
}
for (const entry of lines) {
  if ((entry.type === "enter" || entry.type === "exit") && entry.moduleId === "smoke-app/lib/nft-exhausted.ts") {
    fail(`UNEXPECTED guard call in exhausted module: ${entry.type} ${entry.symbol}`);
  }
}

const expectedModuleObserved = [
  ["smoke-app/app/api/nft/route.ts", "GET"],
  ["smoke-app/app/api/nft-edges/route.ts", "GET"],
];
for (const [modId, sym] of expectedModuleObserved) {
  const key = `${modId}::${sym}`;
  if (!modEnters.has(key) || !modExits.has(key)) {
    fail(`EXPECTED both enter and exit for ${key} (enter=${modEnters.has(key)}, exit=${modExits.has(key)})`);
  }
}

const expectedObserved = [
  "greetAction",
  "Home.inlineAction",
  "loadViaHoistedNested",
  "ShadowPathClass.prototype.run",
  "ShadowPathClass.join",
  "loadPrecollectShadow",
  "makeStaticConst",
  "makeStaticVar",
  "default.prototype.run",
  "default.prototype.staticVar",
  "ScopedHelpers.ping",
  "ScopedArrayShadow.joined",
  "loadLaterParamMock",
  "loadLaterParamMock.callback",
  "loadLaterParamFs",
  "loadLocalDefaultControl",
  "loadQuotedMock",
  "useClassSelfPath",
  "loadLexicalForOfShadow",
  "enumShadowPath",
  "loadSplitParamVarMock",
  "loadSplitParamVarMock.callback",
  "loadShadowedCondProcess",
  "loadShadowedCondRequire",
  "loadShadowedMixedDestructure",
  "loadShadowedWrappedGlobalThis",
  "shadowedImportedProcess",
  "shadowedSeqCreateRequire",
  "runDeepSelfFactory",
  "restParamShadowCwd",
  "loadForOfPatternKey",
  "C.readFileSync",
  "C.prototype.run",
  "runReassignedClass",
  "classDeclSibling",
  "buildMixinResult",
  "edgeSibling",
];
for (const sym of expectedObserved) {
  if (!enters.has(sym) || !exits.has(sym)) {
    fail(`EXPECTED both enter and exit for ${sym} (enter=${enters.has(sym)}, exit=${exits.has(sym)})`);
  }
}

const forbiddenObserved = [
  ...expectedEdgeSkips.map((entry) => entry.slice(0, entry.lastIndexOf(":"))),
  ...expectedExhaustedSkips.map((entry) => entry.slice(0, entry.lastIndexOf(":"))),
  "loadCjsCollision",
];
for (const sym of forbiddenObserved) {
  if (enters.has(sym) || exits.has(sym)) {
    fail(`UNEXPECTED observation for skipped symbol ${sym}`);
  }
}
if (!ok) process.exit(1);
' "$LOG"; then
    FAILED=1
  fi
done

echo
echo "=== webpack watch rebuild after a package rename"
node "$HERE/watch/probe.mjs" "$APP" || FAILED=1

echo
echo "=== fixtures through the built loader, $(node --version)"
node "$HERE/loader/probe.mjs" "$APP" || FAILED=1

echo
echo "=== module reloads with no runtime, $(node --version)"
node --expose-gc "$HERE/reload/probe.mjs" || FAILED=1

echo
echo "=== registry ownership with no runtime, $(node --version)"
node --expose-gc "$HERE/reload/ownership.mjs" || FAILED=1

echo
echo "=== import cycle, $(node --version)"
node "$HERE/cycle/probe.mjs" || FAILED=1

# Every variant and probe still prints its output; any failure fails the run.
if [ "$FAILED" != 0 ]; then
  echo "SMOKE CHECK FAILED"
fi
exit "$FAILED"
