import { useMonitors, type MonitorSilence } from '../source';
import type { Monitor } from '../models';
import { useState, type ReactNode } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import { outlinedButton } from '../../redesign/classes';
import { ConfirmDialog, type ConfirmFact } from '../../redesign/ConfirmDialog';
import { MoreMenu, MoreMenuItem, MoreMenuSeparator } from '../../redesign/MoreMenu';
import { Input } from '../../redesign/input';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import { cn } from '../../cn';
import { monitorLink, sendsToNames } from '../shared/monitor-facts';
import { isSilenced } from '../shared/monitor-state';
import { SILENCE_CHOICES, type SilenceChoice } from '../shared/silence';

/**
 * What the Turn off and Delete dialogs say they close: a count, or, when the read cannot show it has
 * them all (`known` false), the ones found so far as a floor, or that it is not known yet.
 */
export type OpenCount = { count: number; known: boolean };

function closesText({ count, known }: OpenCount): string {
  if (!known) {
    return count > 0
      ? `At least ${count.toLocaleString('en-US')} open firing${count === 1 ? '' : 's'}`
      : 'Its open firings (not known yet)';
  }
  if (count === 0) {
    return 'No open firings';
  }
  return `${count.toLocaleString('en-US')} open firing${count === 1 ? '' : 's'}`;
}

export function MonitorActions({
  monitor,
  open,
  now,
}: {
  monitor: Monitor;
  open: OpenCount;
  /** The page's clock, so Silence and End silence turn with its state. */
  now: number;
}) {
  const navigate = useNavigate();
  const { useGroups, useChanges, useSilence, useRefreshMonitor, useEditLinks, isManaged, toast } =
    useMonitors();
  const managed = isManaged?.(monitor) === true;
  const changes = useChanges();
  const editable = changes !== null && !managed;
  const links = useEditLinks(monitor, editable, managed);
  const duplicate = links.duplicate;
  const groupsById = useGroups();
  const silencing = useSilence();
  const refreshMonitor = useRefreshMonitor();
  const [ask, setAsk] = useState<'turn-off' | 'delete' | null>(null);
  const [askError, setAskError] = useState<string>();
  const silenced = isSilenced(monitor, now);
  const pending = changes?.pending === true;

  const copyLink = async () => {
    try {
      await navigator.clipboard.writeText(monitorLink(monitor.id));
      toast.success('Link copied.');
    } catch {
      toast.error('Could not copy the link.');
    }
  };

  const confirm = async () => {
    if (pending || !changes) {
      return;
    }
    setAskError(undefined);
    if (ask === 'turn-off') {
      const done = await changes.turnOff([monitor]);
      void refreshMonitor?.(monitor.id);
      if (done.length > 0) {
        setAsk(null);
      } else {
        setAskError('Could not turn it off. Try again, or cancel.');
      }
      return;
    }
    // Deleted counts as done when it was already gone, or when only its all-clear did not send
    // (the shared change says so in a second toast).
    if (!changes.remove) return;
    const done = await changes.remove([monitor]);
    if (done.length > 0) {
      setAsk(null);
      void navigate('/monitors');
    } else {
      setAskError('Could not delete it. Try again, or cancel.');
    }
  };

  let silenceControl: ReactNode = null;
  if (!managed && silencing) {
    silenceControl = silenced ? (
      <button
        type="button"
        className={outlinedButton}
        disabled={silencing.pending}
        onClick={() => void silencing.endSilence([monitor])}
      >
        End silence
      </button>
    ) : (
      <SilencePopover monitor={monitor} silencing={silencing} />
    );
  }

  const facts: ConfirmFact[] = [{ label: 'Closes', value: closesText(open) }];
  if (ask === 'delete') {
    facts.push({ label: 'Kept', value: 'Its firings, for 180 days' });
  } else {
    const heard = sendsToNames(monitor, groupsById);
    facts.push({ label: 'All-clear to', value: heard.length > 0 ? heard.join(', ') : 'No group' });
  }

  return (
    <>
      {managed && links.proposal ? (
        <Link to={links.proposal} className={outlinedButton}>
          Change in Struct Agent
        </Link>
      ) : null}
      {editable && links.edit ? (
        <Link to={links.edit} className={outlinedButton}>
          Edit
        </Link>
      ) : null}
      {silenceControl}
      <MoreMenu label="More" variant="control" align="end">
        {editable && changes ? (
          <>
            {monitor.enabled ? (
              <MoreMenuItem onSelect={() => setAsk('turn-off')}>Turn off</MoreMenuItem>
            ) : (
              <MoreMenuItem
                disabled={pending}
                onSelect={() =>
                  void changes.turnOn([monitor]).then(() => refreshMonitor?.(monitor.id))
                }
              >
                Turn on
              </MoreMenuItem>
            )}
            {duplicate ? (
              <MoreMenuItem onSelect={() => void navigate(duplicate)}>Duplicate</MoreMenuItem>
            ) : null}
            <MoreMenuItem onSelect={() => void copyLink()}>Copy link</MoreMenuItem>
            {changes.remove ? (
              <>
                <MoreMenuSeparator />
                <MoreMenuItem destructive onSelect={() => setAsk('delete')}>
                  Delete
                </MoreMenuItem>
              </>
            ) : null}
          </>
        ) : (
          <MoreMenuItem onSelect={() => void copyLink()}>Copy link</MoreMenuItem>
        )}
      </MoreMenu>
      {ask ? (
        <ConfirmDialog
          open
          onOpenChange={(next) => {
            if (!next && !pending) {
              setAsk(null);
              setAskError(undefined);
            }
          }}
          title={ask === 'delete' ? 'Delete this monitor' : 'Turn off this monitor'}
          subject={monitor.name}
          facts={facts}
          confirmLabel={ask === 'delete' ? 'Delete monitor' : 'Turn off'}
          destructive={ask === 'delete'}
          onConfirm={() => void confirm()}
          pending={pending}
          error={askError}
        />
      ) : null}
    </>
  );
}

function SilencePopover({ monitor, silencing }: { monitor: Monitor; silencing: MonitorSilence }) {
  const [open, setOpen] = useState(false);
  const [choice, setChoice] = useState<SilenceChoice>(SILENCE_CHOICES[0].id);
  const [reason, setReason] = useState('');
  const submit = async () => {
    if (silencing.pending) {
      return;
    }
    const done = await silencing.silence([monitor], choice, reason.trim() || undefined);
    if (done.length > 0) {
      setOpen(false);
      setReason('');
    }
  };
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button type="button" className={cn(outlinedButton, open && 'bg-fill-selected')}>
          Silence
        </button>
      </PopoverTrigger>
      <PopoverContent align="end" aria-label="Silence this monitor" className="w-[264px] p-1">
        <div role="radiogroup" aria-label="How long" className="flex flex-col">
          {SILENCE_CHOICES.map((option) => (
            <button
              key={option.id}
              type="button"
              role="radio"
              aria-checked={choice === option.id}
              onClick={() => setChoice(option.id)}
              className={cn(
                'text-ink hover:bg-fill-hover flex h-[30px] w-full items-center justify-between gap-4 rounded-[6px] px-2 text-left text-[12px]',
                choice === option.id && 'bg-fill-selected'
              )}
            >
              <span>{option.label}</span>
              {choice === option.id ? <CheckMark /> : null}
            </button>
          ))}
        </div>
        <div aria-hidden="true" className="bg-hair my-1 h-px" />
        <div className="px-1 pb-2 pt-1">
          <Input
            aria-label="Reason"
            value={reason}
            onChange={(event) => setReason(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                event.preventDefault();
                void submit();
              }
            }}
            className="h-[30px]"
          />
        </div>
        <div className="flex justify-end px-1 pb-1">
          <button
            type="button"
            className={cn(outlinedButton, 'h-7')}
            disabled={silencing.pending}
            onClick={() => void submit()}
          >
            Silence
          </button>
        </div>
      </PopoverContent>
    </Popover>
  );
}

function CheckMark() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="size-3 flex-none">
      <path
        d="M2.5 6.5 L5 9 L9.5 3.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
