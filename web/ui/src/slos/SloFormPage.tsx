import { type ReactNode, useEffect, useRef, useState } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link, useNavigate, useParams, useSearchParams } from 'react-router-dom';
import { toast } from 'sonner';
import { FAST_BURN, percentText, SLOW_BURN } from './slo-view';
import { SloChart } from './SloChart';
import { focusRing, outlinedButton } from '../redesign/classes';
import { ConfirmDialog } from '../redesign/ConfirmDialog';
import { InfoMark } from '../redesign/InfoMark';
import { PageHeader } from '../redesign/PageHeader';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { DAY, MINUTE } from '../redesign/timeWords';
import { Input } from '../redesign/input';
import { RadioGroup, RadioGroupItem } from '../redesign/radio-group';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '../redesign/select';
import { type LeaveTarget, useLeaveGuard } from '../redesign/useLeaveGuard';
import { getGetSloQueryKey, sloRoutes } from './routes';
import { useSlos } from './source';
import { cn } from '../cn';
import { noDataChoices } from '../monitors/form/form-fields';
import { SendsToField } from '../monitors/form/SendsToField';
import { isNotFound, refusalCode, useRefreshSlos, useSloDetail } from './slo-data';
import {
  alertShareText,
  autoName,
  changedMeanwhile,
  draftChanges,
  draftErrors,
  draftFromSlo,
  draftReady,
  draftWords,
  emptyDraft,
  previewRequest,
  rebaseDraft,
  SEVERITY_LABELS,
  toCreate,
  toUpdate,
  type SloDraft,
  type SloWindow,
} from './slo-form';
import {
  changeEffects,
  firedWords,
  placeRefusal,
  type FieldKey,
  type ServerError,
} from './slo-form-effects';
import type { SloDetail } from '../dashboards/models';
import type { SloPreview } from '../dashboards/models';

const PREVIEW_DELAY_MS = 600;
const label = 'text-ink-mid text-[11px] pt-2 md:w-[120px] md:shrink-0';
const fieldError = 'text-status-strong m-0 basis-full text-[11px]';
const wasText = 'text-ink-mid text-[11px] whitespace-nowrap';
const chip = (on: boolean) =>
  cn(
    'inline-flex h-8 cursor-pointer items-center whitespace-nowrap rounded-[6px] border px-3 text-[11px] transition-colors',
    on
      ? 'border-edge-strong bg-fill-selected text-ink font-medium'
      : 'border-edge text-ink hover:bg-fill-hover bg-transparent',
    focusRing
  );

/** The draft's preview request once it has stopped changing for a moment. */
function useSettled<T>(value: T, delay: number): T {
  const [settled, setSettled] = useState(value);
  const key = JSON.stringify(value);
  useEffect(() => {
    const timer = window.setTimeout(() => setSettled(JSON.parse(key) as T), delay);
    return () => window.clearTimeout(timer);
  }, [key, delay]);
  return settled;
}

function Row({ name, children }: { name: string; children: ReactNode }) {
  return (
    <div className="border-hair flex flex-col gap-1.5 border-t py-3 md:flex-row md:gap-4">
      <span className={label}>{name}</span>
      <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

function Was({ text }: { text?: string | null }) {
  return text ? <span className={wasText}>was {text}</span> : null;
}

function Choice<T extends string>({
  value,
  options,
  onChange,
  name,
  disabled,
  className,
}: {
  value: T;
  options: ReadonlyArray<{ value: T; label: string }>;
  onChange: (value: T) => void;
  name: string;
  disabled?: boolean;
  className?: string;
}) {
  return (
    <Select value={value} onValueChange={(next) => onChange(next as T)} disabled={disabled}>
      <SelectTrigger aria-label={name} className={cn('w-auto min-w-[120px]', className)}>
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        {options.map((option) => (
          <SelectItem key={option.value} value={option.value}>
            {option.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

const SEVERITIES = (['info', 'warning', 'critical'] as const).map((value) => ({
  value,
  label: SEVERITY_LABELS[value],
}));
const WINDOWS = ([7, 30, 90] as const).map((days) => ({
  value: String(days),
  label: `${days} days`,
}));

function PreviewPane({ draft, preview }: { draft: SloDraft; preview: PreviewState }) {
  const now = Date.now();
  if (preview.kind === 'blocked') {
    return <p className="text-ink-mid m-0 text-[12px]">{preview.text}</p>;
  }
  if (preview.kind === 'loading') {
    return <LoadingState size="panel" rows={3} label="Running both alerts over the last 7 days" />;
  }
  if (preview.kind === 'failed') {
    return (
      <ErrorState
        size="panel"
        error={preview.error}
        title="Could not run the preview"
        onRetry={preview.retry}
        retrying={preview.retrying}
      />
    );
  }
  const { data } = preview;
  if (data.error) {
    return (
      <ErrorState
        size="panel"
        error={data.error}
        title="Could not read the last 7 days"
        detail={data.error}
        onRetry={preview.retry}
        retrying={preview.retrying}
      />
    );
  }
  if (!data.total) {
    return <p className="text-ink-mid m-0 text-[12px]">Nothing matched in the last 7 days.</p>;
  }
  const target = Number(draft.target);
  const rows = [
    {
      label: 'Attained',
      text:
        data.attainedPercent === null || data.attainedPercent === undefined
          ? '–'
          : `${percentText(data.attainedPercent)}%, against a target of ${percentText(target)}%`,
    },
    { label: 'Fast burn', text: firedWords(data.fastFirings ?? [], now) },
    { label: 'Slow burn', text: firedWords(data.slowFirings ?? [], now) },
  ];
  const since = Date.parse(data.since);
  const until = Date.parse(data.until);
  return (
    <div className="flex flex-col gap-3">
      <SloChart
        label={`Burn rate over the last 7 days, over 1 hour and over 6 hours, against the alert lines at ${FAST_BURN} and ${SLOW_BURN}. Fast burn: ${rows[1].text}. Slow burn: ${rows[2].text}.`}
        from={since}
        to={until}
        series={[
          {
            name: 'over 1 hour',
            tone: 'ink',
            points: (data.points ?? []).map((point) => ({
              at: Date.parse(point.at),
              value: point.burn1h ?? null,
            })),
          },
          {
            name: 'over 6 hours',
            tone: 'soft',
            points: (data.points ?? []).map((point) => ({
              at: Date.parse(point.at),
              value: point.burn6h ?? null,
            })),
          },
        ]}
        lines={[
          { value: FAST_BURN, label: `${FAST_BURN}×` },
          { value: SLOW_BURN, label: `${SLOW_BURN}×` },
        ]}
        shades={(data.fastFirings ?? []).map((firing) => ({
          from: Date.parse(firing.startedAt),
          to: firing.endedAt ? Date.parse(firing.endedAt) : until,
        }))}
        unit="×"
        height={120}
        axis="days"
      />
      <dl className="m-0 flex flex-col gap-1.5 text-[12px]">
        {rows.map((row) => (
          <div key={row.label} className="flex gap-3">
            <dt className="text-ink-mid w-[72px] shrink-0 text-[11px] leading-[18px]">
              {row.label}
            </dt>
            <dd className="text-ink m-0 min-w-0">{row.text}</dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

type PreviewState =
  | { kind: 'blocked'; text: string }
  | { kind: 'loading' }
  | { kind: 'failed'; error: unknown; retry: () => void; retrying: boolean }
  | { kind: 'ready'; data: SloPreview; retry: () => void; retrying: boolean };

function SloForm({
  initial,
  saved,
  slo,
  startName,
  duplicate,
}: {
  initial: SloDraft;
  saved: SloDraft | null;
  slo: SloDetail | null;
  startName?: string;
  duplicate: boolean;
}) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const refresh = useRefreshSlos();
  const { read, useNotificationGroups } = useSlos();
  const groups = useNotificationGroups();
  const editing = saved !== null && slo !== null;
  // What the form opened with, held: a background read of the SLO never moves it, so a save sends
  // only what the person changed since (`toUpdate`), never back what another save changed.
  const [start] = useState<SloDraft>(() => (startName ? { ...initial, name: startName } : initial));
  const [base, setBase] = useState<SloDraft | null>(saved);
  const [draft, setDraft] = useState<SloDraft>(start);
  const [tried, setTried] = useState(false);
  const [saving, setSaving] = useState(false);
  const [refusal, setRefusal] = useState<ServerError | null>(null);
  const [leaving, setLeaving] = useState<LeaveTarget | null>(null);
  const sending = useRef(false);
  const groupName = (id: string) => {
    const name = groups.data?.find((group) => group.id === id)?.name;
    if (name) {
      return name;
    }
    // A saved group is called missing only once the list has loaded.
    return groups.isSuccess ? 'A group that no longer exists' : 'Group';
  };
  const changes = draftChanges(draft, base, groupName);
  const was = Object.fromEntries(changes.map((change) => [change.label, change.was]));
  // What a save would send, from values and ids (never from the words, which two groups can share):
  // whether there is anything to save, and whether leaving loses anything.
  const unsaved = editing && base ? Object.keys(toUpdate(draft, base)).length > 0 : false;
  const dirty = editing ? unsaved : JSON.stringify(draft) !== JSON.stringify(start);
  // Leaving with changes asks first, wherever it starts: Cancel, the back link, a link in the app,
  // the browser's Back or Forward, Search, the workspace switcher, Sign out. A save in flight
  // can't be taken back, so nothing leaves until it answers.
  const leaveFor = useLeaveGuard(dirty || saving, (target) => {
    if (!sending.current) {
      setLeaving(target);
    }
  });

  const errors = draftErrors(draft, { tried, editing });
  const shown: Partial<Record<FieldKey, string>> = { ...errors };
  if (refusal && refusal.field !== 'form') {
    shown[refusal.field] = refusal.text;
  }

  const set = (changes: Partial<SloDraft>) => {
    setDraft((current) => ({ ...current, ...changes }));
    setRefusal(null);
  };

  const servicesParams = { since_seconds: 7 * (DAY / 1000) };
  const services = useQuery({
    queryKey: ['/telemetry/services', servicesParams],
    queryFn: ({ signal }) =>
      read(signal, (request, api) => api.listTelemetryServices(servicesParams, request)),
    select: (response) =>
      response.services.filter((service) => service.traces).map((service) => service.serviceName),
    staleTime: 5 * MINUTE,
  });

  const request = useSettled(previewRequest(draft), PREVIEW_DELAY_MS);
  const live = previewRequest(draft);
  const previewQuery = useQuery({
    queryKey: ['slo-preview', request],
    queryFn: request
      ? ({ signal }) => read(signal, (call, api) => api.previewSlo(request, call))
      : skipToken,
    retry: false,
    staleTime: MINUTE,
  });
  const previewRefusal =
    previewQuery.isError && refusalCode(previewQuery.error) === 'invalid_slo'
      ? placeRefusal(previewQuery.error)
      : null;
  if (previewRefusal && !shown[previewRefusal.field]) {
    shown[previewRefusal.field] = previewRefusal.text;
  }
  let preview: PreviewState;
  if (!live) {
    const marked = Object.keys(draftErrors(draft, { tried: false, editing })).length;
    let text = 'Set a target to see a preview.';
    if (marked) {
      text = `Fix the marked ${marked === 1 ? 'field' : 'fields'} to see a preview.`;
    } else if (!draft.service.trim()) {
      text = 'Choose a service to see a preview.';
    }
    preview = { kind: 'blocked', text };
  } else if (previewRefusal) {
    preview = { kind: 'blocked', text: 'Fix the marked field to see a preview.' };
  } else if (JSON.stringify(live) !== JSON.stringify(request) || previewQuery.isPending) {
    preview = { kind: 'loading' };
  } else if (previewQuery.isError) {
    preview = {
      kind: 'failed',
      error: previewQuery.error,
      retry: () => void previewQuery.refetch(),
      retrying: previewQuery.isFetching,
    };
  } else {
    preview = {
      kind: 'ready',
      data: previewQuery.data,
      retry: () => void previewQuery.refetch(),
      retrying: previewQuery.isFetching,
    };
  }
  const nothingMatched =
    preview.kind === 'ready' && !preview.data.error && preview.data.total === 0;

  const cancelTo = editing && slo ? sloRoutes.slo(slo.id) : sloRoutes.list();

  /**
   * Reads the SLO as saved now. When a save made elsewhere since the form opened changed a field
   * this person changed too, it sends nothing and says which: the form then holds the SLO as saved
   * now with the person's own changes on top, so Save changes again writes theirs over it. Else it
   * sends only what the person changed.
   */
  async function saveChanges(id: string, opened: SloDraft) {
    const data = await queryClient.fetchQuery({
      queryKey: getGetSloQueryKey(id),
      queryFn: ({ signal }) => read(signal, (call, api) => api.getSlo(id, call)),
      staleTime: 0,
    });
    const fresh = draftFromSlo(data);
    const clashing = changedMeanwhile(draft, opened, fresh);
    if (clashing.length) {
      const words = draftWords(fresh, groupName);
      const what = clashing.map((key) => `${words[key].label} is now ${words[key].text}`);
      setBase(fresh);
      setDraft(rebaseDraft(draft, opened, fresh));
      setRefusal({
        field: 'form',
        text: `Changed elsewhere while you were editing: ${what.join('; ')}. Nothing was saved. Save changes again to replace ${what.length === 1 ? 'it' : 'them'} with yours.`,
      });
      return;
    }
    const update = toUpdate(draft, opened);
    if (Object.keys(update).length) {
      await read(undefined, (call, api) => api.updateSlo(id, update, call));
      toast.success(`Saved ${draft.name.trim() || data.name}`);
    }
    await refresh(id);
    void navigate(sloRoutes.slo(id));
  }

  async function submit() {
    if (sending.current) {
      return;
    }
    setTried(true);
    if (!draftReady(draft, editing)) {
      return;
    }
    if (editing && !unsaved && slo) {
      void navigate(sloRoutes.slo(slo.id));
      return;
    }
    sending.current = true;
    setSaving(true);
    setRefusal(null);
    try {
      if (editing && base && slo) {
        await saveChanges(slo.id, base);
      } else {
        const data = await read(undefined, (call, api) => api.createSlo(toCreate(draft), call));
        toast.success(`Created ${data.name}`);
        await refresh(data.id);
        void navigate(sloRoutes.slo(data.id));
      }
    } catch (cause) {
      setRefusal(
        isNotFound(cause)
          ? { field: 'form', text: 'This SLO is not there any more.' }
          : placeRefusal(cause)
      );
      await refresh(slo?.id);
    } finally {
      sending.current = false;
      setSaving(false);
    }
  }

  const latency = draft.indicator === 'latency';
  const effects = editing && base && slo && changes.length ? changeEffects(draft, base, slo) : [];
  const noData = noDataChoices(draft.noData, base?.noData);

  return (
    <>
      <PageHeader
        title={editing ? 'Edit SLO' : 'New SLO'}
        back={
          editing && slo
            ? { label: slo.name, to: sloRoutes.slo(slo.id) }
            : { label: 'Monitors', to: sloRoutes.list() }
        }
        actions={
          <>
            <button
              type="button"
              onClick={() => {
                if (sending.current) {
                  return;
                }
                if (dirty) {
                  setLeaving({ to: cancelTo });
                } else {
                  void navigate(cancelTo);
                }
              }}
              className={cn(outlinedButton, 'border-transparent')}
            >
              Cancel
            </button>
            <button
              type="button"
              onClick={() => void submit()}
              disabled={saving}
              aria-disabled={tried ? !draftReady(draft, editing) : false}
              className={cn(outlinedButton, 'bg-ink text-on-ink hover:bg-ink/90 border-ink')}
            >
              {editing ? 'Save changes' : 'Create SLO'}
            </button>
          </>
        }
      />
      <div className="grid min-w-0 gap-8 lg:grid-cols-[minmax(0,1fr)_minmax(300px,380px)]">
        <form
          aria-label={editing ? 'Edit SLO' : 'New SLO'}
          className="min-w-0"
          onSubmit={(event) => {
            event.preventDefault();
            void submit();
          }}
        >
          <fieldset disabled={saving} className="m-0 min-w-0 border-0 p-0">
            {editing || duplicate ? null : (
              <Row name="Start from">
                <div role="group" aria-label="Start from" className="flex flex-wrap gap-2">
                  <Link
                    to={
                      draft.name.trim()
                        ? `${sloRoutes.newMonitor()}?name=${encodeURIComponent(draft.name.trim())}`
                        : sloRoutes.newMonitor()
                    }
                    className={chip(false)}
                  >
                    Blank
                  </Link>
                  <button type="button" aria-pressed="true" className={chip(true)}>
                    SLO
                  </button>
                </div>
              </Row>
            )}
            <Row name="Name">
              <Input
                aria-label="Name"
                aria-invalid={Boolean(shown.name)}
                value={draft.name}
                placeholder={editing && slo ? slo.name : autoName(draft)}
                maxLength={120}
                onChange={(event) => set({ name: event.target.value })}
                className={cn('min-w-0 flex-1 md:max-w-[360px]', shown.name && 'border-status')}
              />
              <Was text={was.Name} />
              {shown.name ? <p className={fieldError}>{shown.name}</p> : null}
            </Row>
            <Row name="Counts">
              <span className="text-ink-sec text-[12px]">requests to</span>
              <Input
                aria-label="Service"
                aria-invalid={Boolean(shown.service)}
                list="slo-services"
                value={draft.service}
                onChange={(event) => set({ service: event.target.value })}
                className={cn('w-[200px] min-w-0', shown.service && 'border-status')}
              />
              <datalist id="slo-services">
                {(services.data ?? []).map((service) => (
                  <option key={service} value={service} />
                ))}
              </datalist>
              <Was text={was['Counts requests to']} />
              <span className="text-ink-sec text-[12px]">where</span>
              <Input
                aria-label="Filter"
                aria-invalid={Boolean(shown.filter)}
                value={draft.filter}
                placeholder="every request"
                onChange={(event) => set({ filter: event.target.value })}
                className={cn(
                  'min-w-0 flex-1 font-mono md:min-w-[220px]',
                  shown.filter && 'border-status'
                )}
              />
              <InfoMark label="About the filter">
                Leave it empty to count every request to the service. A filter reads like http.route
                = &apos;/v1/login&apos; and uses fields the span rollups keep.
              </InfoMark>
              <Was text={was.Where} />
              {shown.service ? <p className={fieldError}>{shown.service}</p> : null}
              {shown.filter ? <p className={fieldError}>{shown.filter}</p> : null}
              {nothingMatched && !shown.filter && !shown.service ? (
                <p className="text-ink-sec m-0 basis-full text-[11px]">
                  Nothing matched in the last 7 days. An SLO needs requests to count.
                </p>
              ) : null}
            </Row>
            <Row name="Good when">
              {/* Radix's radio group: one Tab stop, arrow keys between the two choices. */}
              <RadioGroup
                aria-label="Good when"
                value={draft.indicator}
                onValueChange={(value) => {
                  const indicator = value === 'latency' ? 'latency' : 'availability';
                  // A latency SLO reads raw spans, kept 30 days: a 90-day window becomes 30.
                  set(
                    indicator === 'latency' && draft.windowDays === 90
                      ? { indicator, windowDays: 30 }
                      : { indicator }
                  );
                }}
                className="flex flex-wrap gap-2"
              >
                {(
                  [
                    ['availability', 'It succeeds'],
                    ['latency', 'It is fast enough'],
                  ] as const
                ).map(([value, text]) => (
                  <label
                    key={value}
                    htmlFor={`slo-good-${value}`}
                    className={cn(chip(draft.indicator === value), 'gap-2')}
                  >
                    <RadioGroupItem id={`slo-good-${value}`} value={value} aria-label={text} />
                    {text}
                  </label>
                ))}
              </RadioGroup>
              {latency ? (
                <span className="flex items-center gap-2">
                  <span className="text-ink-sec text-[12px]">at most</span>
                  <Input
                    aria-label="Milliseconds"
                    aria-invalid={Boolean(shown.latencyMs)}
                    inputMode="numeric"
                    value={draft.latencyMs}
                    onChange={(event) => set({ latencyMs: event.target.value })}
                    className={cn('w-[88px]', shown.latencyMs && 'border-status')}
                  />
                  <span className="text-ink-sec text-[12px]">ms</span>
                </span>
              ) : null}
              <Was text={was['Good when']} />
              {shown.latencyMs ? <p className={fieldError}>{shown.latencyMs}</p> : null}
            </Row>
            <Row name="Target">
              <Input
                aria-label="Target"
                aria-invalid={Boolean(shown.target)}
                inputMode="decimal"
                value={draft.target}
                onChange={(event) => set({ target: event.target.value })}
                className={cn('w-[88px]', shown.target && 'border-status')}
              />
              <span className="text-ink-sec text-[12px]">% over</span>
              <Choice
                name="Window"
                value={String(draft.windowDays)}
                options={latency ? WINDOWS.filter((one) => one.value !== '90') : WINDOWS}
                onChange={(value) => set({ windowDays: Number(value) as SloWindow })}
              />
              <InfoMark label="About the target">
                {Number(draft.target) > 0 && Number(draft.target) < 100
                  ? `At ${percentText(Number(draft.target))}%, 1 request in ${Math.round(
                      1 / (1 - Number(draft.target) / 100)
                    ).toLocaleString(
                      'en-US'
                    )} may fail. Over ${draft.windowDays} days that is the error budget.`
                  : 'The share of these requests that must be good over the window. What is left over is the error budget.'}
              </InfoMark>
              <Was text={was.Target} />
              {shown.target ? <p className={fieldError}>{shown.target}</p> : null}
              {shown.windowDays ? <p className={fieldError}>{shown.windowDays}</p> : null}
            </Row>
            <Row name="Alerts">
              <div className="flex min-w-0 flex-col gap-2">
                {(
                  [
                    ['fastSeverity', 'Fast burn', FAST_BURN, 1],
                    ['slowSeverity', 'Slow burn', SLOW_BURN, 6],
                  ] as const
                ).map(([key, name, rate, hours]) => (
                  <span key={key} className="flex min-w-0 flex-wrap items-center gap-2">
                    <span className="text-ink w-[72px] text-[12px] font-medium">{name}</span>
                    <span className="text-ink-sec min-w-0 text-[12px]">
                      {alertShareText(rate, hours, draft.windowDays)}
                    </span>
                    <Choice
                      name={`${name} severity`}
                      value={draft[key]}
                      options={SEVERITIES}
                      onChange={(value) => set({ [key]: value })}
                    />
                    <Was text={was[name]} />
                  </span>
                ))}
              </div>
              <InfoMark label="About the burn alerts">
                Fast burn fires at {FAST_BURN} times the rate the budget allows, slow burn at{' '}
                {SLOW_BURN} times. Each also needs a shorter window over the same rate, so it clears
                soon after the failures stop: 5 minutes for fast, 30 minutes for slow.
              </InfoMark>
            </Row>
            <Row name="If data stops">
              <Choice
                name="If data stops"
                value={
                  noData.find(
                    ({ setting }) =>
                      setting.behavior === draft.noData.behavior &&
                      (setting.behavior === 'ignore' ||
                        setting.thresholdSeconds === draft.noData.thresholdSeconds)
                  )?.value ?? ''
                }
                options={noData}
                onChange={(value) => {
                  const picked = noData.find((choice) => choice.value === value);
                  if (picked) {
                    set({ noData: picked.setting });
                  }
                }}
              />
              <Was text={was['If data stops']} />
            </Row>
            <Row name="Sends to">
              <SendsToField
                groups={groups}
                groupIds={draft.groupIds}
                onGroupIds={(groupIds) => set({ groupIds })}
                channels={[]}
                onChannels={() => undefined}
                error={shown.groupIds ?? null}
                was={was['Sends to'] ?? ''}
                disabled={saving}
              />
            </Row>
            {refusal?.field === 'form' ? (
              <p role="alert" className="text-status-strong m-0 pt-3 text-[12px]">
                {refusal.text}
              </p>
            ) : null}
          </fieldset>
        </form>
        <aside className="flex min-w-0 flex-col gap-6" aria-label="What this SLO would do">
          {effects.length ? (
            <section className="flex flex-col gap-2.5">
              <div className="flex items-center gap-1.5">
                <h2 className="text-ink m-0 text-[13px] font-medium">With these changes</h2>
                <InfoMark label="About these changes">
                  A new target is applied to the whole {draft.windowDays} days at once, so the
                  budget left changes as soon as it is saved.
                </InfoMark>
              </div>
              <dl className="m-0 flex flex-col gap-1.5 text-[12px]">
                {effects.map((effect) => (
                  <div key={effect.label} className="flex gap-3">
                    <dt className="text-ink-mid w-[80px] shrink-0 text-[11px] leading-[18px]">
                      {effect.label}
                    </dt>
                    <dd className="text-ink m-0 min-w-0">{effect.text}</dd>
                  </div>
                ))}
              </dl>
            </section>
          ) : null}
          <section className="flex flex-col gap-2.5">
            <div className="flex items-center gap-1.5">
              <h2 className="text-ink m-0 text-[13px] font-medium">Over the last 7 days</h2>
              <InfoMark label="About the preview">
                Both alerts are run over the last 7 days of these requests
                {editing
                  ? ', with the changes.'
                  : `. The budget over ${draft.windowDays} days shows once the SLO exists.`}
              </InfoMark>
            </div>
            <PreviewPane draft={draft} preview={preview} />
          </section>
        </aside>
      </div>
      <ConfirmDialog
        open={leaving !== null}
        onOpenChange={(open) => {
          if (!open) {
            setLeaving(null);
          }
        }}
        title="Leave without saving?"
        facts={changes.map((change) => ({
          label: change.label,
          value: `${change.was} to ${change.now}`,
        }))}
        confirmLabel="Discard changes"
        cancelLabel="Keep editing"
        destructive
        onConfirm={() => {
          const target = leaving;
          setLeaving(null);
          setDraft(base ?? start);
          if (target) {
            leaveFor(target);
          }
        }}
      />
    </>
  );
}

/**
 * The page that makes or changes an SLO (`/monitors/slos/new`, `/monitors/slos/:sloId/edit`):
 * what it counts, its target and window, its two burn alerts' severities,
 * what happens when data stops, and where they send; beside them, both alerts run over the last
 * 7 days and, when changing one, what the change does. `?from=<id>` starts a copy (Duplicate);
 * `?name=` keeps a name typed on the monitor form.
 */
export function SloFormPage() {
  const { sloId } = useParams();
  const [params] = useSearchParams();
  const access = useSlos().useAccess();
  const from = params.get('from');
  const sourceId = sloId ?? from ?? '';
  const source = useSloDetail(sourceId);
  const editing = Boolean(sloId);
  const back =
    editing && sloId
      ? { label: 'SLO', to: sloRoutes.slo(sloId) }
      : { label: 'Monitors', to: sloRoutes.list() };

  if (!access.answered) {
    return (
      <div className="flex w-full flex-col">
        <PageHeader title={editing ? 'Edit SLO' : 'New SLO'} back={back} />
        <LoadingState rows={6} label="Checking access" />
      </div>
    );
  }
  if (!access.allowed) {
    return (
      <div className="flex w-full flex-col">
        <PageHeader title={editing ? 'Edit SLO' : 'New SLO'} back={back} />
        <EmptyState title="Only people who may change monitors can change SLOs" />
      </div>
    );
  }
  if (sourceId) {
    if (source.isPending) {
      return (
        <div className="flex w-full flex-col">
          <PageHeader title={editing ? 'Edit SLO' : 'New SLO'} back={back} />
          <LoadingState rows={6} label="Loading SLO" />
        </div>
      );
    }
    if (!source.data) {
      return (
        <div className="flex w-full flex-col">
          <PageHeader title={editing ? 'Edit SLO' : 'New SLO'} back={back} />
          {isNotFound(source.error) ? (
            <EmptyState title="This SLO is not there any more" />
          ) : (
            <ErrorState
              error={source.error}
              title="Could not load this SLO"
              onRetry={() => void source.refetch()}
              retrying={source.isFetching}
            />
          )}
        </div>
      );
    }
  }
  const slo = source.data ?? null;
  const saved = editing && slo ? draftFromSlo(slo) : null;
  const initial = slo ? draftFromSlo(slo, !editing) : emptyDraft();
  return (
    <div className="flex w-full flex-col">
      <SloForm
        key={`${sloId ?? 'new'}:${from ?? ''}`}
        initial={initial}
        saved={saved}
        slo={editing ? slo : null}
        startName={editing ? undefined : (params.get('name') ?? undefined)}
        duplicate={!editing && Boolean(from)}
      />
    </div>
  );
}
