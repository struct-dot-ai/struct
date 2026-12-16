import fs, { default as fsDefaultImport, readFileSync } from 'node:fs';
import * as nodeModule from 'node:module';
import path from 'node:path';
import importedProcess, { cwd as importedProcessCwd } from 'node:process';
import * as importedProcessNs from 'node:process';

let lateFs: typeof import('node:fs');
lateFs = require('node:fs');
const lateAlias = lateFs;

export function loadViaLateAlias(filePath: string): string {
  return lateAlias.readFileSync(filePath, 'utf8').trim();
}

export function loadViaHoistedNested(filePath: string): string {
  function read(): string {
    return localFs.readFileSync(filePath, 'utf8').trim();
  }
  const localFs = require('node:fs') as typeof import('node:fs');
  return read();
}

export function loadConditional(
  useMock: boolean,
  mockFs: { readFileSync(p: string, enc: string): string },
  filePath: string
): string {
  let localFs: { readFileSync(p: string, enc: string): string } = require('node:fs');
  if (useMock) localFs = mockFs;
  return localFs.readFileSync(filePath, 'utf8').trim();
}

export const ShadowPathClass = class path {
  static join(): string {
    return 'safe-class-join';
  }
  run(): string {
    return path.join();
  }
};

export function genuinePathSibling(name: string): string {
  return path.join(process.cwd(), 'data', name);
}

// createRequire() handle literally named `require` in ESM
export function loadViaEsmCreateRequire(
  baseFile: string,
  filePath: string
): { resolved: string; text: string } {
  const require = nodeModule.createRequire(baseFile);
  const resolved = require.resolve('node:fs');
  const text = (require('node:fs') as typeof import('node:fs')).readFileSync(filePath, 'utf8').trim();
  return { resolved, text };
}

// Branch union across two traced kinds (`path` vs `fs`)
export function loadBranchUnion(usePath: boolean, filePath: string): string {
  let reader: any;
  if (usePath) reader = path;
  else reader = fs;
  return usePath ? reader.basename(filePath) : reader.readFileSync(filePath, 'utf8').trim();
}

// Uncalled sibling writer mutating enclosing traced binding
let sharedReader: any = require('node:fs');
export function uncalledChangeReader(): void {
  sharedReader = require('node:path');
}
export function loadAfterUncalledWriter(filePath: string): string {
  return sharedReader.readFileSync(filePath, 'utf8').trim();
}

// Precollection honoring nested lexical shadow (`let reader = path` inside a block)
export function loadPrecollectShadow(filePath: string): string {
  function read(): string {
    return reader.readFileSync(filePath, 'utf8').trim();
  }
  const reader = fs;
  {
    let reader: any;
    reader = path;
    void reader;
  }
  return read();
}

// Class static blocks with own lexical (`const`) and `var` scopes
export function makeStaticConst(): string {
  class C {
    static value = '';
    static {
      const path = ['s', 'const'];
      this.value = path.join('-');
    }
  }
  return C.value;
}

export function makeStaticVar(): string {
  class C {
    static value = '';
    static {
      var path = ['s', 'var'];
      this.value = path.join('-');
    }
  }
  return C.value;
}

// Conditional initializer union (`useFs ? fs : path`)
export function loadConditionalInit(useFs: boolean, filePath: string): string {
  const reader: any = useFs ? fs : path;
  return useFs ? reader.readFileSync(filePath, 'utf8').trim() : reader.basename(filePath);
}

// Loop & switch conditional `var` initializers
export function loadWhileVar(usePath: boolean, filePath: string): string {
  var reader: any = require('node:fs');
  while (usePath) {
    var reader: any = require('node:path');
    break;
  }
  return usePath ? reader.basename(filePath) : reader.readFileSync(filePath, 'utf8').trim();
}

export function loadSwitchVar(usePath: boolean, filePath: string): string {
  var reader: any = require('node:fs');
  switch (usePath) {
    case true:
      var reader: any = require('node:path');
      break;
  }
  return usePath ? reader.basename(filePath) : reader.readFileSync(filePath, 'utf8').trim();
}

// Try/catch exceptional path merge + definite finally overwrite
export function loadTryCatch(useFs: boolean, filePath: string): string {
  let reader: any = fs;
  try {
    if (useFs) throw new Error('expected');
    reader = path;
  } catch {}
  return useFs ? reader.readFileSync(filePath, 'utf8').trim() : reader.basename(filePath);
}

export function loadFinallyOverwrite(
  useFs: boolean,
  mockFs: { readFileSync(p: string, enc: string): string },
  filePath: string
): string {
  let reader: any = fs;
  try {
    if (useFs) throw new Error('expected');
  } catch {} finally {
    reader = mockFs;
  }
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Direct createRequire(...).resolve(file)
export function resolveDirect(baseFile: string, targetFile: string): string {
  return nodeModule.createRequire(baseFile).resolve(targetFile);
}

// Parameter default alias propagation
export function loadParamDefault(
  filePath: string,
  reader: { readFileSync(p: string, enc: BufferEncoding): string } = fs
): string {
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Ignored exported TypeScript namespace
/* struct-observations:ignore */
export namespace IgnoredHelpers {
  export function dir(): string {
    return 'data';
  }
}

// do...while mandatory first iteration before test mutation
export function loadDoWhile(filePath: string): string {
  let reader: any = fs;
  let text = '';
  do {
    text = reader.readFileSync(filePath, 'utf8').trim();
  } while (((reader = path), false));
  return text;
}

// Whole-pattern parameter default preserving transferred alias across nested pattern
export async function loadNestedParamDefault(
  filePath: string,
  { promises: reader }: { promises: { readFile(p: string, enc: BufferEncoding): Promise<string> } } = fs
): Promise<string> {
  return (await reader.readFile(filePath, 'utf8')).trim();
}

// Ordinary destructuring default alias propagation
export function loadObjDefault(
  opts: { reader?: { readFileSync(p: string, enc: BufferEncoding): string } },
  filePath: string
): string {
  const { reader = fs } = opts;
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Intermediate exceptional state inside try block + definite finally overwrite control
export function loadIntermediateThrow(useFs: boolean, filePath: string): string {
  let reader: any = path;
  try {
    reader = fs;
    if (useFs) throw new Error('expected');
    reader = path;
  } catch {}
  return useFs ? reader.readFileSync(filePath, 'utf8').trim() : reader.basename(filePath);
}

export function loadIntermediateFinallyOverwrite(
  useFs: boolean,
  mockFs: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = path;
  try {
    reader = fs;
    if (useFs) throw new Error('expected');
    reader = path;
  } catch {} finally {
    reader = mockFs;
  }
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Namespace with own lexical + var scope shadowing `path`
export namespace ScopedHelpers {
  const path = require('node:fs');
  void path;
  export function ping(): string {
    return 'ns-ping';
  }
}
export namespace ScopedArrayShadow {
  var path = ['ns', 'arr'];
  export function joined(): string {
    return path.join('-');
  }
}

// Repeated var initializers retain traced provenance despite a later mock overwrite
export function loadDefiniteVarMock(
  mockFs: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  var reader: any = fs;
  var reader: any = mockFs;
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Earlier default closure referencing a later parameter (mock shadow vs genuine fs default)
export function loadLaterParamMock(
  callback: () => string = () => process.cwd(),
  process: { cwd: () => string } = { cwd: () => 'mock-cwd' }
): string {
  return callback();
}

export function loadLaterParamFs(
  filePath: string,
  callback: () => string = () => reader.readFileSync(filePath, 'utf8').trim(),
  reader: { readFileSync(p: string, enc: BufferEncoding): string } = fs
): string {
  return callback();
}

// Logical assignments (??=, ||=, &&=)
export function loadLogicalAssign(
  reader: { readFileSync(p: string, enc: BufferEncoding): string } | undefined,
  filePath: string
): string {
  reader ??= fs;
  return reader.readFileSync(filePath, 'utf8').trim();
}
export function loadLogicalOr(
  reader: { readFileSync(p: string, enc: BufferEncoding): string } | null,
  filePath: string
): string {
  reader ||= fs;
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Deferred function body after ordinary initializer with later fs assignment
let deferredReader: any = null;
export function loadDeferredAfterNull(filePath: string): string {
  return deferredReader.readFileSync(filePath, 'utf8').trim();
}
deferredReader = fs;

// Two-iteration do...while where 2nd iteration reads via fs
export function loadDoWhileTwoIter(
  mockFs: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mockFs;
  let iteration = 0;
  let text = '';
  do {
    text = reader.readFileSync(filePath, 'utf8').trim();
  } while (((reader = fs), ++iteration < 2));
  return text;
}

// Sequence expressions `(noop(), fs)`
function seqNoop(): number {
  return 0;
}
const seqReader = (seqNoop(), fs);
export function loadSeqAlias(filePath: string): string {
  return seqReader.readFileSync(filePath, 'utf8').trim();
}
export function loadSeqDirect(filePath: string): string {
  return (seqNoop(), fs).readFileSync(filePath, 'utf8').trim();
}

// Default module provenance (`import { default as ... }` + dynamic `await import('node:fs')`)
export function loadNamedDefault(filePath: string): string {
  return fsDefaultImport.readFileSync(filePath, 'utf8').trim();
}
export async function loadDynamicDefault(filePath: string): Promise<string> {
  const { default: reader } = await import('node:fs');
  return reader.readFileSync(filePath, 'utf8').trim();
}
export function loadLocalDefaultControl(mock: { readFileSync(p: string): string }, p: string): string {
  return mock.readFileSync(p);
}

// AssignmentExpression return values (`??=` and `=`)
export function loadNullishExpr(
  reader: { readFileSync(p: string, enc: BufferEncoding): string } | null,
  filePath: string
): string {
  return (reader ??= require('node:fs') as typeof import('node:fs')).readFileSync(filePath, 'utf8').trim();
}
export function loadAssignExpr(filePath: string): string {
  let other: any;
  const reader = (other = fs);
  void other;
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Loop condition back-edge (`while` and `for`) transitioning from mock to fs
export function loadWhileCondBackedge(
  mock: { existsSync(p: string): boolean },
  filePath: string
): boolean {
  let reader: { existsSync(p: string): boolean } = mock;
  let iteration = 0;
  let found = false;
  while (reader.existsSync(filePath) && iteration++ < 2) {
    found = true;
    reader = fs;
  }
  return found;
}
export function loadForCondBackedge(
  mock: { existsSync(p: string): boolean },
  filePath: string
): number {
  let reader: { existsSync(p: string): boolean } = mock;
  let count = 0;
  for (let i = 0; i < 2 && reader.existsSync(filePath); i++, reader = fs) {
    count++;
  }
  return count;
}

// Future assignment inside condition expression (`if ((condReader = fs)) {}`)
let condFutureReader: any = null;
export function loadCondFutureWrite(filePath: string): string {
  return condFutureReader.readFileSync(filePath, 'utf8').trim();
}
if ((condFutureReader = fs)) {
  // assigned in condition
}

// Sibling function initializing enclosing reader after deferred reader declaration
let siblingInitReader: any = null;
export function loadSiblingOrder(filePath: string): string {
  return siblingInitReader.readFileSync(filePath, 'utf8').trim();
}
function setupSiblingReader(): void {
  siblingInitReader = fs;
}
setupSiblingReader();

// Declarator initializer side effect before alias binding
export function loadSeqInitSideEffect(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mock;
  const alias = ((reader = fs), reader);
  void reader;
  return alias.readFileSync(filePath, 'utf8').trim();
}

// Non-block for...of and for...in back-edge analysis
export function loadForOfNonBlock(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mock;
  let text = '';
  for (const item of [1, 2]) ((text = reader.readFileSync(filePath, 'utf8').trim()), (reader = fs), void item);
  return text;
}
export function loadForInNonBlock(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mock;
  let text = '';
  for (const k in { a: 1, b: 2 }) ((text = reader.readFileSync(filePath, 'utf8').trim()), (reader = fs), void k);
  return text;
}

// Three-iteration chained aliases across do, while, and for
export function loadDoChain(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let a: any = mock;
  let b: any = mock;
  let i = 0;
  let text = '';
  do ((text = a.readFileSync(filePath, 'utf8').trim()), (a = b), (b = fs));
  while (++i < 3);
  return text;
}
export function loadWhileChain(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let a: any = mock;
  let b: any = mock;
  let i = 0;
  let text = '';
  while (i++ < 3) ((text = a.readFileSync(filePath, 'utf8').trim()), (a = b), (b = fs));
  return text;
}
export function loadForChain(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let a: any = mock;
  let b: any = mock;
  let text = '';
  for (let i = 0; i < 3; i++) ((text = a.readFileSync(filePath, 'utf8').trim()), (a = b), (b = fs));
  return text;
}

// Nested destructuring declarations, assignments, and parameter defaults
const {
  promises: { readFile: nestedReadFileDecl },
} = fs;
export async function loadNestedDestructureDecl(filePath: string): Promise<string> {
  return (await nestedReadFileDecl(filePath, 'utf8')).trim();
}
let nestedReadFileAssign: typeof fs.promises.readFile;
({
  promises: { readFile: nestedReadFileAssign },
} = fs);
export async function loadNestedDestructureAssign(filePath: string): Promise<string> {
  return (await nestedReadFileAssign(filePath, 'utf8')).trim();
}
export async function loadNestedDestructureParam(
  filePath: string,
  { promises: { readFile: rf } }: { promises: { readFile(p: string, enc: BufferEncoding): Promise<string> } } = fs
): Promise<string> {
  return (await rf(filePath, 'utf8')).trim();
}

// Sibling write using later-declared alias via fixed-point precollection
let chainedSiblingReader: any = null;
export function loadChainedSiblingLateDep(filePath: string): string {
  return chainedSiblingReader.readFileSync(filePath, 'utf8').trim();
}
function setupChainedSibling(): void {
  chainedSiblingReader = lateFsDep;
}
const lateFsDep = require('node:fs') as typeof import('node:fs');
setupChainedSibling();

// Static block writing enclosing reader via local alias
let staticBlockReader: any = null;
export function loadStaticBlockFuture(filePath: string): string {
  return staticBlockReader.readFileSync(filePath, 'utf8').trim();
}
class StaticBlockInitializer {
  static {
    const localFs = require('node:fs') as typeof import('node:fs');
    staticBlockReader = localFs;
  }
}
void StaticBlockInitializer;

// Simple catch(reader) with same-named var initializer (Annex B.3.5) and destructured var
export function loadCatchVarShadow(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  var reader: any = fs;
  try {
    throw new Error('expected');
  } catch (reader) {
    var reader: any = mock;
    void reader;
  }
  return reader.readFileSync(filePath, 'utf8').trim();
}

export function loadCatchDestructuredVarShadow(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  var reader: any = fs;
  try {
    throw new Error('expected');
  } catch (reader) {
    var { reader } = { reader: mock as any };
    void reader;
  }
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Quoted destructuring keys on traced module vs mock
export function loadQuotedKey(filePath: string): string {
  const { 'readFileSync': rf } = fs;
  return rf(filePath, 'utf8').trim();
}
export function loadQuotedMock(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  const { 'readFileSync': rf } = mock;
  return rf(filePath, 'utf8').trim();
}

// Destructuring defaults and receiver side effects
export function loadDeclDefaultAfterRhs(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mock;
  const { value = reader.readFileSync(filePath, 'utf8').trim() } = ((reader = fs), {} as { value?: string });
  return value;
}
export function loadReceiverSideEffect(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = mock;
  return ((reader = fs), reader).readFileSync(filePath, 'utf8').trim();
}

// Deferred writes via local reassignment, parameter default, nested closure, and class-expression self-name
let deferredLocalReader: any = null;
export function loadDeferredLocal(filePath: string): string {
  return deferredLocalReader.readFileSync(filePath, 'utf8').trim();
}
function setupDeferredLocal(): void {
  let local: any = null;
  local = fs;
  deferredLocalReader = local;
}
setupDeferredLocal();

let deferredParamReader: any = null;
export function loadDeferredParamDefault(filePath: string): string {
  return deferredParamReader.readFileSync(filePath, 'utf8').trim();
}
function setupDeferredParamDefault(local: any = fs): void {
  deferredParamReader = local;
}
setupDeferredParamDefault();

let deferredNestedReader: any = null;
export function loadDeferredNested(filePath: string): string {
  return deferredNestedReader.readFileSync(filePath, 'utf8').trim();
}
function setupDeferredNested(): void {
  function apply(): void {
    deferredNestedReader = local;
  }
  const local = fs;
  apply();
}
setupDeferredNested();

let classSelfPathHolder: any = null;
export function useClassSelfPath(): string {
  return classSelfPathHolder.join('c', 'self');
}
const DeferredSelfPathClass = class path {
  static join(a: string, b: string): string {
    return `${a}-${b}`;
  }
  static setup(): void {
    classSelfPathHolder = path;
  }
};
DeferredSelfPathClass.setup();

// do...while break exit & lexical vs reused for...of target
export function loadDoBreak(
  stop: boolean,
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let reader: any = fs;
  do {
    if (stop) break;
    reader = mock;
  } while (false);
  return reader.readFileSync(filePath, 'utf8').trim();
}
export function loadLexicalForOfShadow(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string
): string {
  let text = '';
  for (const fs of [mock]) {
    text = fs.readFileSync(filePath, 'utf8').trim();
  }
  return text;
}

// Local TypeScript enum shadow across function scope
export function enumShadowPath(): number {
  enum path {
    join = 99,
  }
  return path.join;
}

// Nine-link alias chain exceeding 8 passes
let chain1: any, chain2: any, chain3: any, chain4: any, chain5: any, chain6: any, chain7: any, chain8: any, chain9: any;
function advanceNineLinkChain(): void {
  chain1 = chain2;
  chain2 = chain3;
  chain3 = chain4;
  chain4 = chain5;
  chain5 = chain6;
  chain6 = chain7;
  chain7 = chain8;
  chain8 = chain9;
  chain9 = fs;
}
for (let step = 0; step < 9; step++) advanceNineLinkChain();
export function loadNineLinkChain(filePath: string): string {
  return chain1.readFileSync(filePath, 'utf8').trim();
}

// Catch-parameter default evaluated before catch-body lexical shadow
export function loadCatchDefaultBeforeBodyShadow(): string {
  try {
    throw {};
  } catch ({ value = path.join('data', 'sample.txt') }: any) {
    const path = { join: () => 'wrong-mock' };
    void path;
    return value;
  }
}

// Split parameter/body var environments when parameters have expressions (ECMAScript 10.2.11)
export function loadSplitParamVarMock(
  mock: { readFileSync(p: string, enc: BufferEncoding): string },
  filePath: string,
  reader: any = mock,
  callback: () => string = () => reader.readFileSync(filePath, 'utf8').trim()
): string {
  var reader: any = fs;
  void reader;
  return callback();
}

export function loadSplitParamVarReal(
  filePath: string,
  reader: any = fs
): string {
  var reader: any;
  return reader.readFileSync(filePath, 'utf8').trim();
}

// Conditional and logical process/require receivers + shadowed mock controls
export function loadCondProcess(
  choose: boolean,
  mock: { cwd(): string }
): string {
  return (choose ? process : mock).cwd();
}
export function loadLogicalProcess(choose: boolean): string {
  return (choose && process).cwd();
}
export function loadCondRequire(
  choose: boolean,
  mock: { resolve(id: string): string },
  baseFile: string,
  targetFile: string
): string {
  const customReq = nodeModule.createRequire(baseFile);
  return (choose ? customReq : mock).resolve(targetFile);
}
export function loadShadowedCondProcess(
  choose: boolean,
  process: { cwd(): string },
  mock: { cwd(): string }
): string {
  return (choose ? process : mock).cwd();
}
export function loadShadowedCondRequire(
  choose: boolean,
  require: { resolve(id: string): string },
  mock: { resolve(id: string): string },
  id: string
): string {
  return (choose ? require : mock).resolve(id);
}

// Mixed-origin destructuring (process | fs, createRequire | fs, process | createRequire) + lexical shadow controls
const mixedProcOrFs: any = true ? process : fs;
const { cwd: mixedDeclProcFsCwd } = mixedProcOrFs;
export function loadMixedDeclProcFs(): string {
  return mixedDeclProcFsCwd();
}
let mixedAssignProcFsCwd: any;
({ cwd: mixedAssignProcFsCwd } = mixedProcOrFs);
export function loadMixedAssignProcFs(): string {
  return mixedAssignProcFsCwd();
}
export function loadMixedDeclReqFs(baseFile: string, targetFile: string): string {
  const customReq = nodeModule.createRequire(baseFile);
  const receiver: any = true ? customReq : fs;
  const { resolve } = receiver;
  return resolve(targetFile);
}
export function loadMixedAssignReqFs(baseFile: string, targetFile: string): string {
  const customReq = nodeModule.createRequire(baseFile);
  const receiver: any = true ? customReq : fs;
  let resolve: any;
  ({ resolve } = receiver);
  return resolve(targetFile);
}
export function loadMixedDeclProcReq(baseFile: string, targetFile: string): string {
  const customReq = nodeModule.createRequire(baseFile);
  const receiver: any = true ? customReq : process;
  const { resolve } = receiver;
  return resolve(targetFile);
}
export function loadMixedAssignProcReq(baseFile: string, targetFile: string): string {
  const customReq = nodeModule.createRequire(baseFile);
  const receiver: any = true ? customReq : process;
  let resolve: any;
  ({ resolve } = receiver);
  return resolve(targetFile);
}
export function loadShadowedMixedDestructure(
  process: { cwd(): string },
  require: { resolve(id: string): string },
  fs: any
): string {
  const { cwd } = (true ? process : fs) as any;
  const { resolve } = (true ? require : process) as any;
  return `${cwd()}:${resolve('x')}`;
}

// Assignment loop pattern with noncomputed property key matching an imported traced API name
export function loadForOfPatternKey(items: Array<{ readFileSync: number }>): number {
  let value = 0;
  for ({ readFileSync: value } of items) {
    // noncomputed key `readFileSync` is a property name, not an API reference
  }
  return value;
}

// TypeScript-cast `(globalThis as any).process.cwd()` direct, aliased, and shadowed controls
export function wrappedGlobalThisCwdDirect(): string {
  return (globalThis as any).process.cwd();
}
export function wrappedGlobalThisCwdAlias(): string {
  const proc = (globalThis as any).process;
  return proc.cwd();
}
export function loadShadowedWrappedGlobalThis(globalThis: { process: { cwd(): string } }): string {
  return (globalThis as any).process.cwd();
}

// Imported & required `node:process` forms + shadow controls
export function importedProcessDefaultCwd(): string {
  return importedProcess.cwd();
}
export function importedProcessNsCwd(): string {
  return importedProcessNs.cwd();
}
export function importedProcessNamedCwd(): string {
  return importedProcessCwd();
}
export function requiredProcessCwd(): string {
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const proc = require('node:process') as typeof import('node:process');
  return proc.cwd();
}
export function shadowedImportedProcess(importedProcess: { cwd(): string }): string {
  return importedProcess.cwd();
}

// Sequence-expression `createRequire` callee + shadowed control
export function resolveSeqCreateRequire(baseFile: string, targetFile: string): string {
  const req = (0, nodeModule.createRequire)(baseFile);
  return req.resolve(targetFile);
}
export function shadowedSeqCreateRequire(
  nodeModule: { createRequire(base: string): { resolve(id: string): string } },
  baseFile: string,
  targetFile: string
): string {
  const req = (0, nodeModule.createRequire)(baseFile);
  return req.resolve(targetFile);
}

// Deeply nested self-returning factory call chain (verifies linear O(n) classifier performance)
const selfFactory: any = () => selfFactory;
export function runDeepSelfFactory(): boolean {
  const out = selfFactory()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()()();
  return out === selfFactory;
}

// Rest-parameter pattern defaults + shadow control
export function restParamDefaultCwd(...[p = process]: any[]): string {
  return p.cwd();
}
export function restParamDestructuredCwd(...[{ cwd } = process]: any[]): string {
  return cwd();
}
export function restParamShadowCwd(process: { cwd(): string }, ...[p = process]: any[]): string {
  return p.cwd();
}

function mixin<T extends { helper(): string }>(spec: T) {
  return class Base {
    callHelper(): string {
      return spec.helper();
    }
  };
}

/* struct-observations:ignore */
export const { ignoredDefault = () => 'ignored-default-ok' } = {} as {
  ignoredDefault?: () => string;
};

export function buildMixinResult(): string {
  /* struct-observations:ignore */
  class C extends mixin({
    helper() {
      return 'ignored-mixin-ok';
    },
  }) {}
  return new C().callHelper();
}

export function edgeSibling(): string {
  return 'edge-sibling-ok';
}
