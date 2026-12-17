import type React from 'react';
import { canUseBuilder, type BuilderDocument } from '../telemetry/explore-document';
import type { ExploreDraft } from './useExploreDraft';

/** Apple keyboards run on ⌘, every other on Ctrl. */
export const isMac = () => /Macintosh|iPhone|iPad/.test(navigator.userAgent);

/** ⌘↵ on a Mac, Ctrl↵ elsewhere, outside an input method's composition. */
export function isRunShortcut(event: React.KeyboardEvent): boolean {
  return (
    event.key === 'Enter' &&
    (isMac() ? event.metaKey : event.ctrlKey) &&
    !event.altKey &&
    !event.shiftKey &&
    !event.nativeEvent.isComposing
  );
}

/** The draft as its tab's builder edits it, or null when StructQL alone can show it. */
export function builderDocument(draft: ExploreDraft): BuilderDocument | null {
  return draft.shows && draft.document && canUseBuilder(draft.document) ? draft.document : null;
}
