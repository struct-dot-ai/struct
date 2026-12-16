// A stand-in guard runtime: binds every site and logs module/enter/exit calls as
// JSON lines to $STRUCT_FAKE_LOG.
import { appendFileSync } from 'node:fs';

const LOG = process.env.STRUCT_FAKE_LOG ?? '/tmp/observations-next-smoke-calls.log';
const log = (entry) => appendFileSync(LOG, `${JSON.stringify(entry)}\n`);
let next = 0;

globalThis[Symbol.for('struct.observations.runtime/1')] = {
  module(moduleId, file, sites, skipped) {
    log({
      type: 'module',
      moduleId,
      sites: sites.map((s) => s.symbol),
      ...(Array.isArray(skipped) && skipped.length > 0
        ? { skipped: skipped.map((s) => `${s.symbol}:${s.detail ?? s.reason}`) }
        : {}),
    });
    const symbols = new Map();
    return {
      slots: sites.map(() => 1),
      enter(slot, _self, args) {
        const token = ++next;
        // Log first: if logging throws, the guard drops the token and no entry is left behind.
        log({ type: 'enter', moduleId, symbol: sites[slot].symbol, args });
        symbols.set(token, sites[slot].symbol);
        return token;
      },
      exit(token, kind, value) {
        const symbol = symbols.get(token);
        // Each token ends once; forget it so repeated requests don't pile up.
        symbols.delete(token);
        log({
          type: 'exit',
          moduleId,
          symbol,
          kind,
          value: value && typeof value === 'object' ? Object.prototype.toString.call(value) : value,
        });
      },
    };
  },
};
