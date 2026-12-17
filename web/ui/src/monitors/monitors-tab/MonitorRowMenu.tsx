import { useMonitors } from '../source';
import { MoreMenu, MoreMenuItem } from '../../redesign/MoreMenu';
import { isSyntheticRule } from '../shared/monitor-facts';
import { SilenceMenuItems } from '../shared/SilenceMenuItems';
import type { MonitorView } from './monitors-tab-view';
import type { MonitorActions } from './useMonitorActions';

export function MonitorRowMenu({
  view,
  canConfigure,
  actions,
}: {
  view: MonitorView;
  canConfigure: boolean;
  actions: MonitorActions;
}) {
  const { monitor, state } = view;
  const { changes, silencing } = actions;
  const remove = changes?.remove;
  const managed = useMonitors().isManaged?.(monitor);
  const changeable = canConfigure && !managed && !isSyntheticRule(monitor);
  return (
    <MoreMenu variant="row" label={`More for ${monitor.name}`}>
      {managed || !silencing ? null : (
        <SilenceMenuItems
          state={state}
          disabled={actions.pending}
          onSilence={(choice) => void silencing.silence([monitor], choice)}
          onEndSilence={() => void silencing.endSilence([monitor])}
        />
      )}
      {changeable && changes ? (
        <MoreMenuItem
          disabled={actions.pending}
          onSelect={() =>
            void (state === 'off' ? changes.turnOn([monitor]) : changes.turnOff([monitor]))
          }
        >
          {state === 'off' ? 'Turn on' : 'Turn off'}
        </MoreMenuItem>
      ) : null}
      {changeable && remove ? (
        <MoreMenuItem destructive onSelect={() => void remove([monitor])}>
          Delete
        </MoreMenuItem>
      ) : (
        <MoreMenuItem onSelect={() => void actions.copyLink(monitor)}>Copy link</MoreMenuItem>
      )}
    </MoreMenu>
  );
}
