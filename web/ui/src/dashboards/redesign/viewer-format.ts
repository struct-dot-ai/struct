/**
 * The layout forms the viewer adds to `struct.dashboard/v1` (stacks, tabs, repeated sections and
 * unit heights), as the redesigned viewer reads them: the generated contract's types, under the
 * names the viewer uses.
 */
import type {
  DashboardV1,
  LayoutCell,
  LayoutRow,
  LayoutStack,
  PanelHeight,
  Section,
  SectionRepeat,
  Tab,
} from '../dashboard-v1';

export type StackCell = LayoutStack;
export type { LayoutCell, LayoutRow, SectionRepeat };
export type ViewerSection = Section;
export type ViewerTab = Tab;
export type ViewerPanelHeight = PanelHeight;
/** A dashboard document with exactly one of `layout`, `sections` and `tabs`. */
export type ViewerDocument = DashboardV1;

/** The document as the redesigned viewer reads it: the original, never the old viewer's shape. */
export function viewerDocument(document: DashboardV1): ViewerDocument {
  return document;
}
