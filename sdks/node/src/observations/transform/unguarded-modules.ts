/**
 * Registers modules the transform left unguarded, as their header would have. It has no Babel
 * imports, so the load-time hook can register what its transform thread reports.
 */
import type { SkippedFunction } from './transform.js';

/** `Symbol.for` key of the guard registry (seam A), as the transform's header reads it. */
const RUNTIME_SYMBOL = Symbol.for('struct.observations.runtime/1');

/**
 * Registers a loaded module that has no guards (a sloppy-mode file) the way its header would
 * have: through a runtime's `module()` when one owns the guards, else in the lazy registry's
 * `skipped` map, which a runtime reads when it starts. A definition naming one of its functions
 * then reports `unsupported_capability` instead of waiting for an import that already happened.
 * Never throws.
 */
export function registerUnguardedModule(id: string, file: string, skipped: readonly SkippedFunction[]): void {
  try {
    const holder = globalThis as unknown as Record<symbol, unknown>;
    let registry = holder[RUNTIME_SYMBOL] as Record<string, unknown> | undefined;
    if (registry === undefined) {
      registry = { v: 2, modules: [], skipped: { __proto__: null } };
      holder[RUNTIME_SYMBOL] = registry;
    }
    if (registry === null || typeof registry !== 'object') return;
    const entries = skipped.map((item) => ({ ...item }));
    // Always kept as plain data in `skipped`, as a header keeps it, so the reasons outlive a
    // runtime that stops (it hands records back weakly) and reach the next one.
    // A registry an older header made has no `skipped` map yet: the runtime reads it whatever
    // the registry's version.
    if (registry.skipped === null || typeof registry.skipped !== 'object') {
      registry.skipped = { __proto__: null };
    }
    (registry.skipped as Record<string, unknown>)[id] = { id, file, skipped: entries };
    if (typeof registry.module === 'function') {
      (registry.module as (id: string, file: string, sites: unknown[], skipped: unknown[]) => unknown)(
        id,
        file,
        [],
        entries
      );
    }
  } catch {
    // Registration is best effort: the module loads unchanged either way.
  }
}
