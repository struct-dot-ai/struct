import { ConfirmDialog, type ConfirmFact } from '../../redesign/ConfirmDialog';
import { sendsToNames } from '../shared/monitor-facts';
import type { Monitor, MonitorFiringListItem } from '../models';
import type { CheckActions } from './useCheckActions';

function plural(n: number, word: string): string {
  return `${n.toLocaleString('en-US')} ${word}${n === 1 ? '' : 's'}`;
}

/**
 * Who hears the all-clear, in the monitor form's words: the dispatcher sends it only to those the
 * rule sends to that were told of the firing, so a group added since hears nothing. It names what
 * the rule sends to as the people among which those told hear it.
 */
function allClearWords(open: number | undefined, among: readonly string[] | undefined): string {
  if (among?.length === 0) {
    return 'Nobody: its alert sends to no one';
  }
  const told = open !== undefined && open > 1 ? 'them' : 'it';
  return `Those told of ${told}, among ${among ? among.join(', ') : 'its alert’s groups'}`;
}

/**
 * The dialog before a check is turned off or deleted. Either turns off or deletes
 * its alert rule, which closes the rule's open firing and sends the all-clear, so the dialog
 * names both. While the open firings are not known it does not
 * count them.
 */
export function CheckAskDialog({
  actions,
  rule,
  openFirings,
  groupsById,
}: {
  actions: CheckActions;
  /** The check's alert rule, when it has one and the monitor list has it. */
  rule: Monitor | undefined;
  /** The rule's open firings; undefined while they are not known. */
  openFirings: readonly MonitorFiringListItem[] | undefined;
  groupsById: ReadonlyMap<string, { name: string }>;
}) {
  const { ask } = actions;
  if (!ask) {
    return null;
  }
  const { check } = ask;
  const hasAlert = Boolean(check.alertMonitorId);
  const hasHeaders = Object.keys(check.headers ?? {}).length > 0;
  const closing: ConfirmFact[] = [];
  if (hasAlert) {
    const open = openFirings?.length;
    if (open === undefined) {
      closing.push({ label: 'Closes', value: 'Its alert’s open firing, if there is one' });
    } else if (open > 0) {
      const streak = check.consecutiveFailures;
      closing.push({
        label: 'Closes',
        value:
          open === 1 && streak > 0
            ? `1 open firing: failed ${plural(streak, 'run')} in a row`
            : plural(open, 'open firing'),
      });
    }
    if (open === undefined || open > 0) {
      closing.push({
        label: 'All-clear to',
        value: allClearWords(open, rule ? sendsToNames(rule, groupsById) : undefined),
      });
    }
  }
  const deletes = ['The check'];
  if (hasAlert) {
    deletes.push('its alert');
  }
  if (hasHeaders) {
    deletes.push('its stored header values');
  }
  const facts: ConfirmFact[] =
    ask.kind === 'turn-off'
      ? [
          { label: 'Stops', value: 'Its runs, until it is turned on again' },
          ...(hasAlert ? [{ label: 'Turns off', value: 'Its alert' }] : []),
          ...closing,
          { label: 'Keeps', value: 'Its settings and its past runs' },
        ]
      : [
          {
            label: 'Deletes',
            value:
              deletes.length > 1
                ? `${deletes.slice(0, -1).join(', ')} and ${deletes[deletes.length - 1]}`
                : deletes[0],
          },
          ...closing,
          { label: 'Kept', value: 'Its past runs, as metrics, until they expire' },
        ];
  return (
    <ConfirmDialog
      open
      onOpenChange={(next) => {
        if (!next) {
          actions.closeAsk();
        }
      }}
      title={ask.kind === 'turn-off' ? 'Turn off this check' : 'Delete this check'}
      subject={check.name}
      facts={facts}
      confirmLabel={ask.kind === 'turn-off' ? 'Turn off' : 'Delete check'}
      destructive={ask.kind === 'delete'}
      onConfirm={() => void actions.confirm()}
      pending={actions.pending}
      error={actions.askError}
    />
  );
}
