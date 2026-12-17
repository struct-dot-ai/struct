import { ChevronDown, ZoomOut } from 'lucide-react';
import { raisedSurface } from '../../redesign/classes';
import { InfoMark } from '../../redesign/InfoMark';
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from '../../redesign/dropdown-menu';
import { cn } from '../../cn';
import { useDashboardInteraction } from './DashboardInteractionContext';
import { marksCapNote } from './useDashboardMarks';
import { timeLabel } from './viewer-time';
import { controlButton } from './ViewerControls';

const menuSurface = cn(raisedSurface, 'min-w-40 rounded-[8px] p-1');

/** After drag to zoom, beside the time range: back to the window the zoom left. */
export function ViewerZoomBack() {
  const { zoomBack } = useDashboardInteraction();
  if (!zoomBack) {
    return null;
  }
  const label = `Back to ${timeLabel(zoomBack.time)}`;
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      onClick={zoomBack.go}
      className={cn(controlButton, 'px-2')}
    >
      <ZoomOut aria-hidden="true" className="size-3.5" />
    </button>
  );
}

const MARK_CHOICES = [
  ['deploys', 'Deploys'],
  ['firings', 'Firings'],
] as const;

/**
 * What every time chart marks: the workspace's deploys and monitor firings, each on or off. Only
 * the kinds the workspace can read are offered; with none, there is no switch.
 */
export function ViewerMarks() {
  const { marks } = useDashboardInteraction();
  const { offered, kinds, setKinds, more } = marks;
  const choices = MARK_CHOICES.filter(([kind]) => offered[kind]);
  if (choices.length === 0) {
    return null;
  }
  const deploys = offered.deploys && kinds.deploys;
  const firings = offered.firings && kinds.firings;
  let value = 'Off';
  if (deploys && firings) {
    value = 'Deploys, firings';
  } else if (deploys) {
    value = 'Deploys';
  } else if (firings) {
    value = 'Firings';
  }
  const note = marksCapNote(more);
  return (
    <span className="inline-flex items-center gap-1.5">
      <DropdownMenu modal={false}>
        <DropdownMenuTrigger aria-label={`Marks: ${value}`} className={controlButton}>
          <span className="text-ink-mid">Marks</span>
          <span>{value}</span>
          <ChevronDown aria-hidden="true" className="text-ink-muted size-3 shrink-0" />
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="start"
          aria-label="Marks on the time charts"
          className={menuSurface}
        >
          {choices.map(([kind, label]) => (
            <DropdownMenuCheckboxItem
              key={kind}
              checked={kinds[kind]}
              onSelect={(event) => event.preventDefault()}
              onCheckedChange={(on) => setKinds({ ...kinds, [kind]: on })}
              className="text-[12px]"
            >
              {label}
            </DropdownMenuCheckboxItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
      {note ? <InfoMark label="About the marks">{note}</InfoMark> : null}
    </span>
  );
}
