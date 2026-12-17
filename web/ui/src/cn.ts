import { clsx, type ClassValue } from 'clsx';
import { twMerge } from 'tailwind-merge';

/** The variant for classes that apply only under the redesign's skin. */
const SKIN = 'skin:';
const SKIN_CACHE_LIMIT = 2000;
const skinResolved = new Map<string, string>();

/**
 * Utilities a caller often overrides in part: one side of a padding (`pl-8` over `px-2.5`), one
 * dimension of a size (`h-6` over `size-8`), one corner (`rounded-r-none` over `rounded-[6px]`).
 */
const PARTLY_OVERRIDABLE = /^(?:p|px|py|size|rounded)(?:-|$)/;

function droppedByLater(name: string, laterPlain: string[]) {
  // Whether `name` itself is gone from the merge; later classes that override each other (a
  // caller's `flex-none` over a primitive's `flex-1`) do not count.
  return !twMerge(name, ...laterPlain)
    .split(' ')
    .includes(name);
}

/**
 * Whether later plain classes override `unskinned`: one of the same kind replaces it, or, for a
 * padding, size or corner, one replaces a part of it (a class `unskinned` would itself replace).
 * The caller's part must win, so the skin class goes and the primitive's plain class serves the
 * rest.
 */
function overridden(unskinned: string, laterPlain: string[]) {
  if (droppedByLater(unskinned, laterPlain)) {
    return true;
  }
  // A state-qualified skin class (`data-[size=default]:h-8`) restyles the same property as the
  // plain one, so a caller's unqualified `h-9` overrides it too. A caller's qualified class is
  // compared as written above (`data-[state=active]:bg-transparent` over the same state's).
  const bare = unskinned.replace(/^(?:data-\[[^\]]*\]:)+/, '');
  if (
    bare !== unskinned &&
    droppedByLater(
      bare,
      laterPlain.filter((name) => !name.includes(':'))
    )
  ) {
    return true;
  }
  return (
    PARTLY_OVERRIDABLE.test(unskinned) &&
    laterPlain.some((name) => twMerge(name, unskinned) === unskinned)
  );
}

/**
 * A `skin:` class outranks a plain class by specificity, so a caller's `h-6` would lose to a
 * primitive's `skin:h-8`. Drop each `skin:` class that a plain class in a later argument
 * overrides (see `overridden`: one of the same kind, or a part of a padding, size or corner).
 * Within one argument (a primitive's own classes, in any order) a `skin:` class and the plain
 * class it restyles both stay.
 */
function mergeWithSkin(parts: string[]) {
  const key = parts.join('\n');
  const cached = skinResolved.get(key);
  if (cached !== undefined) {
    return cached;
  }
  const kept = parts.map((part, index) => {
    const laterPlain = parts
      .slice(index + 1)
      .flatMap((later) => later.split(' '))
      .filter((name) => name !== '' && !name.startsWith(SKIN));
    if (laterPlain.length === 0 || !part.includes(SKIN)) {
      return part;
    }
    return part
      .split(' ')
      .filter((name) => !name.startsWith(SKIN) || !overridden(name.slice(SKIN.length), laterPlain))
      .join(' ');
  });
  const result = twMerge(kept.join(' '));
  if (skinResolved.size >= SKIN_CACHE_LIMIT) {
    skinResolved.clear();
  }
  skinResolved.set(key, result);
  return result;
}

/**
 * Joins class names and resolves conflicts, later classes winning. With the shared primitives'
 * `skin:` classes, a plain class in a later argument (a caller's `className`) also overrides a
 * `skin:` class of the same kind, so what a caller passes still wins. Without `skin:` classes
 * the result is `twMerge(clsx(...))`.
 */
export function cn(...inputs: ClassValue[]) {
  const merged = twMerge(clsx(inputs));
  if (!merged.includes(SKIN) || inputs.length < 2) {
    return merged;
  }
  return mergeWithSkin(inputs.map((input) => clsx(input)).filter((part) => part !== ''));
}
