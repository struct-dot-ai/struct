import fs from 'node:fs';

class C {
  static readFileSync() {
    return 'mock';
  }
  run() {
    return C.readFileSync();
  }
}

const Original = C;
// Reassigning the outer binding does not change the class body's immutable internal `C`.
C = fs;

export function runReassignedClass() {
  return new Original().run();
}

export function classDeclSibling() {
  return 'class-decl-sibling-ok';
}
