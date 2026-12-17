import { ConfirmDialog, type ConfirmFact } from '../../redesign/ConfirmDialog';
import { sendsToNames } from '../shared/monitor-facts';
import type { MonitorActions } from './useMonitorActions';

/** "Ledger lag, Pool saturation, and 3 more". */
function names(list: ReadonlyArray<{ name: string }>): string {
  const shown = list.slice(0, 4).map((item) => item.name);
  const more = list.length - shown.length;
  return more > 0 ? `${shown.join(', ')}, and ${more} more` : shown.join(', ');
}

function count(n: number, word: string): string {
  return `${n.toLocaleString('en-US')} ${word}${n === 1 ? '' : 's'}`;
}

export function MonitorAskDialog({
  actions,
  groupsById,
}: {
  actions: MonitorActions;
  groupsById: ReadonlyMap<string, { name: string }>;
}) {
  const { ask } = actions;
  if (!ask) {
    return null;
  }
  const many = ask.monitors.length > 1;
  const open = ask.firings.count;
  // Until every open firing has been read, the count is a floor, never "No open firings".
  let closes = open > 0 ? count(open, 'open firing') : 'No open firings';
  if (!ask.firings.known) {
    closes =
      open > 0
        ? `At least ${count(open, 'open firing')}`
        : `${many ? 'Their' : 'Its'} open firings, if any (the count could not be read)`;
  }
  const facts: ConfirmFact[] = [];
  let title: string;
  let confirmLabel: string;
  if (ask.kind === 'delete') {
    title = many ? `Delete ${count(ask.monitors.length, 'monitor')}` : 'Delete this monitor';
    confirmLabel = many ? `Delete ${count(ask.monitors.length, 'monitor')}` : 'Delete monitor';
    if (many) {
      facts.push({ label: 'Deletes', value: names(ask.monitors) });
    }
    facts.push({ label: 'Closes', value: closes });
    facts.push({ label: 'Kept', value: `${many ? 'Their' : 'Its'} firings, for 180 days` });
  } else {
    title = many ? `Turn off ${count(ask.monitors.length, 'monitor')}` : 'Turn off this monitor';
    confirmLabel = 'Turn off';
    if (many) {
      facts.push({ label: 'Turns off', value: names(ask.monitors) });
    }
    facts.push({ label: 'Closes', value: closes });
    const heard = [
      ...new Set(ask.monitors.flatMap((monitor) => sendsToNames(monitor, groupsById))),
    ];
    facts.push({
      // The groups it sends to; only those its firings were announced to hear the all-clear.
      label: 'All-clear may go to',
      value: heard.length > 0 ? names(heard.map((name) => ({ name }))) : 'No group',
    });
  }
  return (
    <ConfirmDialog
      open
      onOpenChange={(next) => {
        if (!next && !actions.pending) {
          actions.closeAsk();
        }
      }}
      title={title}
      subject={many ? undefined : ask.monitors[0].name}
      facts={facts}
      confirmLabel={confirmLabel}
      destructive={ask.kind === 'delete'}
      onConfirm={() => void actions.confirm()}
      pending={actions.pending}
      error={actions.askError}
    />
  );
}
