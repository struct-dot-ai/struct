'use strict';

const path = require('node:path');

var cjsReader;
function loadCjsCollision(file) {
  return cjsReader.readFileSync(file, 'utf8').trim();
}
cjsReader = require('node:fs');
const moduleLoadText = loadCjsCollision(path.join(process.cwd(), 'data', 'sample.txt'));
const Worker = 1;
void Worker;

function makeStaticVar() {
  class C {
    static value = '';
    static {
      var path = ['s', 'var'];
      this.value = path.join('-');
    }
  }
  return C.value;
}

module.exports = class Worker {
  run() {
    return moduleLoadText;
  }
  staticVar() {
    return makeStaticVar();
  }
};
cjsReader = { readFileSync: () => 'mock-overwrite' };
