/**
 * Minimal glob matching for the optional `include` and `exclude` settings.
 *
 * Supports `**` (any number of path segments), `*` (anything but `/`), `?` (one
 * character but `/`) and `{a,b}` alternatives. Paths and patterns use `/`; a
 * leading `./` on a pattern is ignored.
 */
export function globToRegExp(glob: string): RegExp {
  let pattern = glob.replace(/\\/g, '/');
  if (pattern.startsWith('./')) pattern = pattern.slice(2);
  let out = '';
  let braces = 0;
  for (let i = 0; i < pattern.length; i++) {
    const c = pattern[i]!;
    if (c === '*') {
      if (pattern[i + 1] === '*') {
        i++;
        if (pattern[i + 1] === '/') {
          i++;
          out += '(?:.*/)?';
        } else {
          out += '.*';
        }
      } else {
        out += '[^/]*';
      }
    } else if (c === '?') {
      out += '[^/]';
    } else if (c === '{') {
      braces++;
      out += '(?:';
    } else if (c === '}' && braces > 0) {
      braces--;
      out += ')';
    } else if (c === ',' && braces > 0) {
      out += '|';
    } else {
      out += c.replace(/[.+^$()|[\]\\{}]/g, '\\$&');
    }
  }
  out += ')'.repeat(braces);
  return new RegExp(`^${out}$`);
}

/** True when any glob matches any of the candidate paths. */
export function matchesAny(candidates: string[], globs: readonly string[]): boolean {
  for (const glob of globs) {
    const re = globToRegExp(glob);
    for (const candidate of candidates) {
      if (re.test(candidate.replace(/\\/g, '/'))) return true;
    }
  }
  return false;
}
