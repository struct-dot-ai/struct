import type React from 'react';

/**
 * Enter with no modifier, outside an input method's composition: the only Enter that runs a typed
 * edit or picks a match. The page takes ⌘↵ (Ctrl↵) before a field sees it, and Enter
 * with any other modifier does nothing.
 */
export function isPlainEnter(event: React.KeyboardEvent): boolean {
  return (
    event.key === 'Enter' &&
    !event.nativeEvent.isComposing &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.altKey &&
    !event.shiftKey
  );
}
