/**
 * Class names the redesign's shared pieces have in common. The pieces in this folder
 * write the colour roles (`bg-sheet`, `text-ink-muted`, `border-edge` ...) as plain classes,
 * without `skin:`.
 *
 * The values are the prototype's defaults: 32px controls with a 6px corner, 11px control text,
 * 12px body text, 8px corners on boxes and menus, rows of 13px by 16px with hairline dividers.
 */

import { focusRing } from '../classes';
export { focusRing };
/** The main button: outlined, ink text, an edge of 28% ink. */
export const outlinedButton = `inline-flex h-8 shrink-0 cursor-pointer items-center justify-center gap-1.5 whitespace-nowrap rounded-[6px] border border-edge-control bg-transparent px-3.5 text-[11px] font-medium text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;

/** A small borderless square button for an icon, as in a pager or a row's menu. */
export const quietIconButton = `inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-[6px] border-0 bg-transparent p-0 text-ink transition-colors hover:bg-fill-hover disabled:cursor-default disabled:opacity-35 disabled:hover:bg-transparent ${focusRing}`;

/** What floats above a page: menus, popovers and hover notes. */
export const raisedSurface = 'border-0 bg-raised text-ink shadow-(--raised-shadow)';

/** One item in a menu. */
export const menuItem =
  'relative flex h-[30px] cursor-pointer select-none items-center gap-2 rounded-[6px] px-2 text-[12px] text-ink outline-hidden focus:bg-fill-hover focus:text-ink data-[disabled]:pointer-events-none data-[disabled]:opacity-50 [&_svg]:pointer-events-none [&_svg]:shrink-0';
