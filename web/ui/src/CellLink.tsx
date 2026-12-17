import { Link, type LinkProps } from 'react-router-dom';

/**
 * Makes one cell of a table row open the row's page: a link that covers the cell, kept out of the
 * tab order and of the accessibility tree, beside the row's one named link. The cell must be
 * `relative`. The named link covers its own cell the same way (`after:absolute after:inset-0`).
 *
 * Never stretch one link over the whole row from a positioned `<tr>`. Safari through 26.0 positions
 * nothing against a table row, so there the last row's link covered the whole page and a click
 * anywhere opened that row.
 */
export function CellLink({ to, state }: Pick<LinkProps, 'to' | 'state'>) {
  return (
    <Link to={to} state={state} tabIndex={-1} aria-hidden="true" className="absolute inset-0" />
  );
}
