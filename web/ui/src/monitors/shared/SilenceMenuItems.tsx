import { MoreMenuItem } from '../../redesign/MoreMenu';
import { SILENCE_CHOICES, type SilenceChoice } from './silence';
import type { MonitorStateKey } from './monitor-state';

export function SilenceMenuItems({
  state,
  onSilence,
  onEndSilence,
  disabled,
}: {
  state: MonitorStateKey;
  onSilence: (choice: SilenceChoice) => void;
  onEndSilence: () => void;
  disabled?: boolean;
}) {
  if (state === 'off') {
    return null;
  }
  if (state === 'silenced') {
    return (
      <MoreMenuItem disabled={disabled} onSelect={onEndSilence}>
        End silence
      </MoreMenuItem>
    );
  }
  return (
    <>
      {SILENCE_CHOICES.map((choice) => (
        <MoreMenuItem key={choice.id} disabled={disabled} onSelect={() => onSilence(choice.id)}>
          {choice.label}
        </MoreMenuItem>
      ))}
    </>
  );
}
