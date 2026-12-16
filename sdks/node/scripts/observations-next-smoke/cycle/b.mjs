import { aFn } from './a.mjs';

// a.mjs imports this module first, so this runs before a.mjs's own body (and its
// guard header): aFn is hoisted, but its module's slot array is still undefined.
export const bValue = aFn(4);
