import { useEffect, useState, type ComponentType, type ReactNode } from 'react';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { Input } from '../../redesign/input';
import { cn } from '../../cn';
import {
  canAddDraft,
  DESTINATION_KIND_WORDS,
  DESTINATION_KINDS,
  INVESTIGATE_WORDS,
  isPagerDutyRoutingKey,
  isWebhookAddress,
  REMIND_CHOICES,
  type DestinationDraft,
  type DestinationKind,
  type DestinationRow,
} from './group-view';

export const choiceButton = (pressed: boolean) =>
  cn(
    'h-7 cursor-pointer rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover disabled:cursor-default disabled:opacity-50',
    pressed && 'bg-fill-selected font-medium',
    focusRing
  );

type DestinationChoicesProps = {
  rows: readonly DestinationRow[];
  draft: DestinationDraft;
  onChange: (patch: Partial<DestinationDraft>) => void;
};

export function PagerDutyRoutingKey({
  draft,
  onChange,
  switchToService,
  connectAction,
}: Pick<DestinationChoicesProps, 'draft' | 'onChange'> & {
  switchToService?: () => void;
  connectAction?: ReactNode;
}) {
  const region = draft.region ?? 'us';
  const typedBadKey = draft.value.trim() !== '' && !isPagerDutyRoutingKey(draft.value);
  return (
    <div className="flex flex-col gap-2">
      <div role="group" aria-label="PagerDuty setup" className="flex flex-wrap gap-1.5">
        {switchToService ? (
          <button
            type="button"
            aria-pressed={false}
            onClick={switchToService}
            className={choiceButton(false)}
          >
            Connected service
          </button>
        ) : null}
        <button type="button" aria-pressed className={choiceButton(true)}>
          Routing key
        </button>
      </div>
      <label className="flex flex-col gap-1">
        <span className="text-ink-mid text-[11px]">Events API v2 routing key</span>
        <Input
          type="password"
          aria-label="PagerDuty routing key"
          aria-invalid={typedBadKey || undefined}
          placeholder="32-character hexadecimal routing key"
          value={draft.value}
          onChange={(event) => onChange({ value: event.target.value })}
          className="h-8 md:text-[12px]"
        />
        {typedBadKey ? (
          <span className="text-status text-[11px]">A 32-character hexadecimal routing key</span>
        ) : null}
      </label>
      <div role="group" aria-label="PagerDuty region" className="flex items-center gap-1.5">
        <span className="text-ink-mid mr-1 text-[11px]">Region</span>
        {(['us', 'eu'] as const).map((r) => (
          <button
            key={r}
            type="button"
            aria-pressed={region === r}
            onClick={() => onChange({ region: r })}
            className={choiceButton(region === r)}
          >
            {r.toUpperCase()}
          </button>
        ))}
      </div>
      <label className="flex flex-col gap-1">
        <span className="text-ink-mid text-[11px]">Label (optional)</span>
        <Input
          type="text"
          aria-label="PagerDuty label"
          placeholder="e.g. Payments On-Call"
          value={draft.label ?? ''}
          onChange={(event) => onChange({ label: event.target.value })}
          className="h-8 md:text-[12px]"
        />
      </label>
      {connectAction}
      <p className="text-ink-mid m-0 text-[11px]">
        Triggers on firing and auto-resolves on all-clear. PagerDuty deduplicates reminders onto the
        open incident.
      </p>
    </div>
  );
}

export type AddDestinationProps = {
  rows: readonly DestinationRow[];
  pending: boolean;
  onAdd: (draft: DestinationDraft) => void;
  onCancel: () => void;
};

type Pickers = {
  SlackChannelPicker?: ComponentType<{
    selectedIds: string[];
    onSelect: (channel: { id: string; name: string }) => void;
  }>;
  PhoneChoices?: ComponentType<{
    rows: readonly DestinationRow[];
    value: string;
    onPick: (number: string) => void;
  }>;
  IMessageChoices?: ComponentType<{
    rows: readonly DestinationRow[];
    value: string;
    onPick: (item: { value: string; where: string; chat?: boolean }) => void;
  }>;
  PagerDutyChoices?: ComponentType<DestinationChoicesProps>;
};

function slackChannelId(value: string) {
  const text = value.trim();
  if (/^[CG][A-Z0-9]{6,30}$/.test(text)) return text;
  if (text.length <= 256 && !text.startsWith('#') && text.includes('/')) {
    return text.match(/[CG][A-Z0-9]{6,}/)?.[0];
  }
}

export function AddDestination({
  rows,
  pending,
  onAdd,
  onCancel,
  SlackChannelPicker,
  PhoneChoices,
  IMessageChoices,
  PagerDutyChoices,
}: AddDestinationProps & Pickers) {
  const visibleKinds = DESTINATION_KINDS.filter(
    (kind) => (kind !== 'imessage' || IMessageChoices) && (kind !== 'sms' || PhoneChoices)
  );
  const [draft, setDraft] = useState<DestinationDraft>({
    kind: 'slack',
    value: '',
    remindSeconds: 0,
  });
  const draftAllowed = visibleKinds.includes(draft.kind);
  useEffect(() => {
    if (!draftAllowed) {
      setDraft((now) => ({ kind: 'slack', value: '', remindSeconds: now.remindSeconds }));
    }
  }, [draftAllowed]);
  const change = (patch: Partial<DestinationDraft>) => setDraft((now) => ({ ...now, ...patch }));
  const pickKind = (kind: DestinationKind) =>
    setDraft((now) => ({
      kind,
      value: '',
      remindSeconds: now.remindSeconds,
      ...(kind === 'pagerduty'
        ? {
            pagerdutyMode: PagerDutyChoices ? ('service' as const) : ('routing_key' as const),
            region: 'us' as const,
          }
        : {}),
    }));
  const manualSlack = draft.kind === 'slack' && !SlackChannelPicker;
  const channel = manualSlack ? slackChannelId(draft.value) : undefined;
  const candidate = channel ? { ...draft, value: channel } : draft;
  const ready =
    draftAllowed &&
    (!manualSlack || Boolean(channel && draft.botToken?.trim())) &&
    canAddDraft(rows, candidate) &&
    !pending;
  const typedBadAddress =
    draft.kind === 'webhook' && draft.value.trim() !== '' && !isWebhookAddress(draft.value);
  const slackIds = rows.filter((row) => row.kind === 'slack').map((row) => row.receiver);

  return (
    <div className="border-edge mt-3 flex flex-col gap-3 rounded-[8px] border p-3">
      <span className="text-ink text-[12px] font-medium">Add destination</span>
      <div role="group" aria-label="Kind" className="flex flex-wrap gap-1.5">
        {visibleKinds.map((kind) => (
          <button
            key={kind}
            type="button"
            aria-pressed={draft.kind === kind}
            onClick={() => pickKind(kind)}
            className={choiceButton(draft.kind === kind)}
          >
            {DESTINATION_KIND_WORDS[kind]}
          </button>
        ))}
      </div>
      {draft.kind === 'slack' && SlackChannelPicker ? (
        <div className="flex flex-col gap-1.5">
          <span className="text-ink-mid text-[11px]">Channel</span>
          <div className="max-h-[240px] overflow-y-auto">
            <SlackChannelPicker
              selectedIds={slackIds}
              onSelect={(channel) => change({ value: channel.id, label: `#${channel.name}` })}
            />
          </div>
          {draft.value ? (
            <span className="text-ink text-[12px]">{draft.label ?? draft.value}</span>
          ) : null}
        </div>
      ) : null}
      {manualSlack ? (
        <>
          <label className="flex flex-col gap-1.5">
            <span className="text-ink-mid text-[11px]">Slack channel ID or link</span>
            <Input
              value={draft.value}
              onChange={(event) => change({ value: event.target.value })}
              maxLength={256}
              aria-invalid={Boolean(draft.value && !channel) || undefined}
              className="h-8 md:text-[12px]"
            />
          </label>
          <label className="flex flex-col gap-1.5">
            <span className="text-ink-mid text-[11px]">Slack bot token</span>
            <Input
              type="password"
              autoComplete="off"
              value={draft.botToken ?? ''}
              onChange={(event) => change({ botToken: event.target.value })}
              className="h-8 md:text-[12px]"
            />
          </label>
        </>
      ) : null}
      {draft.kind === 'webhook' ? (
        <label className="flex flex-col gap-1.5">
          <span className="text-ink-mid text-[11px]">Address</span>
          <Input
            type="url"
            aria-label="Webhook address"
            aria-invalid={typedBadAddress || undefined}
            value={draft.value}
            onChange={(event) => change({ value: event.target.value })}
            className="h-8 md:text-[12px]"
          />
          {typedBadAddress ? (
            <span className="text-status text-[11px]">An https:// address</span>
          ) : null}
        </label>
      ) : null}
      {draft.kind === 'sms' && PhoneChoices ? (
        <div className="flex flex-col gap-1.5">
          <span className="text-ink-mid text-[11px]">Verified numbers</span>
          <PhoneChoices rows={rows} value={draft.value} onPick={(value) => change({ value })} />
        </div>
      ) : null}
      {draft.kind === 'imessage' && IMessageChoices ? (
        <div className="flex flex-col gap-1.5">
          <span className="text-ink-mid text-[11px]">People and chats</span>
          <IMessageChoices
            rows={rows}
            value={draft.value}
            onPick={(item) => change({ value: item.value, label: item.where, chat: item.chat })}
          />
          <div role="group" aria-label="When told" className="flex flex-wrap gap-1.5 pt-1">
            {([false, true] as const).map((investigate) => (
              <button
                key={String(investigate)}
                type="button"
                aria-pressed={Boolean(draft.investigate) === investigate}
                onClick={() => change({ investigate })}
                className={choiceButton(Boolean(draft.investigate) === investigate)}
              >
                {investigate ? INVESTIGATE_WORDS.investigate : INVESTIGATE_WORDS.tell}
              </button>
            ))}
          </div>
        </div>
      ) : null}
      {draft.kind === 'pagerduty' ? (
        <div className="flex flex-col gap-1.5">
          <span className="text-ink-mid text-[11px]">PagerDuty</span>
          {PagerDutyChoices ? (
            <PagerDutyChoices rows={rows} draft={draft} onChange={change} />
          ) : (
            <PagerDutyRoutingKey draft={draft} onChange={change} />
          )}
        </div>
      ) : null}
      <div role="group" aria-label="Reminds" className="flex flex-wrap items-center gap-1.5">
        <span className="text-ink-mid mr-1 text-[11px]">Reminds</span>
        {REMIND_CHOICES.map((choice) => (
          <button
            key={choice.seconds}
            type="button"
            aria-pressed={draft.remindSeconds === choice.seconds}
            onClick={() => change({ remindSeconds: choice.seconds })}
            className={choiceButton(draft.remindSeconds === choice.seconds)}
          >
            {choice.label}
          </button>
        ))}
      </div>
      <div className="flex justify-end gap-2">
        <button type="button" onClick={onCancel} className={cn(outlinedButton, 'h-7 px-3')}>
          Cancel
        </button>
        <button
          type="button"
          disabled={!ready}
          aria-busy={pending || undefined}
          onClick={() => {
            if (ready) {
              onAdd(candidate);
            }
          }}
          className={cn(outlinedButton, 'h-7 px-3 disabled:cursor-default disabled:opacity-50')}
        >
          Add destination
        </button>
      </div>
    </div>
  );
}
