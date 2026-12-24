import { Link } from 'react-router-dom';
import { silencedAlertMonitors } from './slo-view';
import { MoreMenu, MoreMenuItem } from '../redesign/MoreMenu';
import { sloRoutes } from './routes';
import { SilenceMenuItems } from '../monitors/shared/SilenceMenuItems';
import type { SloActions } from './useSloActions';
import type { MonitorStateKey } from '../monitors/shared/monitor-state';
import type { Slo } from '../dashboards/models';

/**
 * An SLO's menu: silence choices or End silence for both burn alerts, for every member;
 * Edit, Duplicate, Turn off or on, and Delete for a person who may change monitors. With one alert
 * silenced and the other not, the SLO's state is the other's, and End silence is offered beside
 * the silence choices so the remaining silence can still be ended. An app that offers neither
 * silences nor changes to this person shows no menu.
 */
export function SloMenu({
  slo,
  state,
  canConfigure,
  actions,
  variant = 'row',
}: {
  slo: Slo;
  state: MonitorStateKey;
  canConfigure: boolean;
  actions: SloActions;
  variant?: 'row' | 'control';
}) {
  const partlySilenced =
    state !== 'off' && state !== 'silenced' && silencedAlertMonitors(slo).length > 0;
  if (!actions.canSilence && !canConfigure) {
    return null;
  }
  return (
    <MoreMenu variant={variant} label={`More for ${slo.name}`}>
      {actions.canSilence ? (
        <SilenceMenuItems
          state={state}
          disabled={actions.pending}
          onSilence={(choice) => actions.silence(slo, choice)}
          onEndSilence={() => actions.endSilence(slo)}
        />
      ) : null}
      {actions.canSilence && partlySilenced ? (
        <MoreMenuItem disabled={actions.pending} onSelect={() => actions.endSilence(slo)}>
          End silence
        </MoreMenuItem>
      ) : null}
      {canConfigure ? (
        <>
          <MoreMenuItem asChild>
            <Link to={sloRoutes.edit(slo.id)}>Edit</Link>
          </MoreMenuItem>
          <MoreMenuItem asChild>
            <Link to={`${sloRoutes.create()}?from=${encodeURIComponent(slo.id)}`}>Duplicate</Link>
          </MoreMenuItem>
          <MoreMenuItem
            disabled={actions.pending}
            onSelect={() => (state === 'off' ? actions.turnOn(slo) : actions.askTurnOff(slo))}
          >
            {state === 'off' ? 'Turn on' : 'Turn off'}
          </MoreMenuItem>
          <MoreMenuItem
            destructive
            disabled={actions.pending}
            onSelect={() => actions.askDelete(slo)}
          >
            Delete
          </MoreMenuItem>
        </>
      ) : null}
    </MoreMenu>
  );
}
