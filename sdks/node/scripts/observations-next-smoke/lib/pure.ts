/*#__PURE__*/ makeUnused('pure-call-probe-55aa');

import { makeUnused } from './pure-target';

export function pureHelper() {
  // A second use keeps the minifier from inlining makeUnused into the pure call.
  return makeUnused('pure-helper').label;
}
