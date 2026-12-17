import type { Monitor, MonitorFiringListItem } from '../models';
import type { MonitorCreate, MonitorUpdate } from './source';
import { useMemo, useRef, useState, type ComponentProps, type ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { toast } from 'sonner';
import type { MonitorFormSource } from './source';
import {
  conditionGroupKeys,
  ensurePresentationForCreate,
  type ConditionSourceConfig,
} from '../condition/conditionDocument';
import { conditionRuleOf, withConditionRule, type ConditionRule } from './conditionRule';
import {
  conditionEffectiveWindow,
  describeDetectText,
  formatConditionDuration,
  formatConditionValue,
  unitOf,
} from '../condition/describeCondition';
import { savedDeliveryFrom, type DispatchConfig, type SavedDelivery } from './dispatchConfigs';
import type { BacktestRequestInput } from './MonitorBacktestPanel';
import {
  conditionSettingsFrom,
  conditionSettingsPayload,
  deriveScopeAndParams,
  extractCreateErrorMessage,
  formWithTemplate,
  hydrateFormFromMonitor,
  initialState,
  isGrouped,
  NO_DATA_BEHAVIOR_DEFAULT,
  NO_DATA_THRESHOLD_DEFAULT_SECONDS,
  presetBacktestRequest,
  presetBacktestWaiting,
  presetExpansionRequest,
  presetMonitorPayload,
  suggestSavedDescription,
  suggestSavedName,
  templateBacktestRequest,
  templateMonitorPayload,
  type ConditionSettings,
  type FormState,
} from './monitorFormModel';
import { SCOPE_ACROSS_ALL, SCOPE_FAN_OUT, type TemplateMeta } from './monitorTemplateCatalog';
import { focusRing } from '../../redesign/classes';
import { ConfirmDialog } from '../../redesign/ConfirmDialog';
import { InfoMark } from '../../redesign/InfoMark';
import type { PageBack } from '../../redesign/PageHeader';
import { type LeaveTarget, useLeaveGuard } from '../../redesign/useLeaveGuard';
import { cn } from '../../cn';
import { SEVERITY_WORDS } from '../shared/severity';
import {
  afterSavingWords,
  changedFields,
  channelWords,
  clearsWord,
  COMPARATOR_WORDS,
  countWords,
  duplicateName,
  durationWords,
  firingsClosedBySave,
  firingsWords,
  holdWords,
  noDataWords,
  type FieldReading,
} from './form-fields';
import { ChoiceMenu, FieldInput, FieldRow } from './FormControls';
import { FormLayout, LeaveDialog } from './FormLayout';
import { IdentityRows, RuleRows, type WasReadings } from './RuleRows';
import { SendsToField } from './SendsToField';

function MonitorDestinations({
  adapter,
  ...props
}: Omit<ComponentProps<typeof SendsToField>, 'groups'> & { adapter: MonitorFormSource }) {
  const groups = adapter.useNotificationGroups();
  return <SendsToField {...props} groups={groups} />;
}

/** What the page knows around the form. */
export type FormContext = {
  adapter: MonitorFormSource;
  back: { label: string; to: string };
  /** Why the form only shows the monitor; null when the person may change it. */
  readOnly: string | null;
  /** Names other monitors have; null while the list is not known. */
  otherNames: ReadonlySet<string> | null;
  /** The monitor's open firings while editing; `firings` is null until they load. */
  open: { firings: MonitorFiringListItem[] | null; failed: boolean; retry: () => void } | null;
  /** Group names by id, for "was" and the save dialog; empty until they load. */
  groupNames: ReadonlyMap<string, string>;
  /** Reads that failed to refresh while the form shows them as last read, each with Try again. */
  stale: ReadonlyArray<{ text: string; retry: () => void }>;
};

type Mode = 'new' | 'duplicate' | 'edit';

const READING_LABELS: Record<keyof WasReadings, string> = {
  measure: 'Measures',
  value: 'Limit',
  op: 'Fires when it is',
  hold: 'For',
  every: 'Checking every',
  win: 'Looks at the last',
  each: 'For each',
  clear: 'Clears after',
  nodata: 'If data stops',
  sev: 'Severity',
  groups: 'Sends to',
  name: 'Name',
  desc: 'Description',
};

type Readings = Record<keyof WasReadings, string>;

function compare(
  was: Readings | null,
  now: Readings
): { was: WasReadings; changes: FieldReading[] } {
  if (!was) {
    return { was: {}, changes: [] };
  }
  const keys = Object.keys(READING_LABELS) as Array<keyof WasReadings>;
  const readings = keys.map((key) => ({
    key,
    label: READING_LABELS[key],
    was: was[key],
    now: now[key],
  }));
  const changes = changedFields(readings);
  return {
    was: Object.fromEntries(changes.map((change) => [change.key, change.was])),
    changes,
  };
}

function groupsWords(ids: readonly string[], names: ReadonlyMap<string, string>): string {
  return ids.length ? ids.map((id) => names.get(id) ?? 'a group').join(', ') : 'No group';
}

/** Sends to as it reads: its groups, then the monitor's own channels (which can only be removed). */
function sendsToWords(
  ids: readonly string[],
  names: ReadonlyMap<string, string>,
  channels: readonly DispatchConfig[]
): string {
  const groups = ids.length ? groupsWords(ids, names) : '';
  return [groups, ...channels.map(channelWords)].filter(Boolean).join(', ') || 'No group';
}

/**
 * Who can hear a save's all-clear for the firings it closes. The dispatcher sends it to each
 * receiver the monitor sends to after the save that was told of the firing: a destination new to
 * the monitor (a group added now) was told of nothing and gets none, and one the monitor no longer
 * sends to gets none either. So it names what the monitor sends to after the save, as the people
 * among which those told hear it.
 */
function allClearWords(
  closes: readonly MonitorFiringListItem[] | null,
  groups: readonly string[],
  channels: readonly DispatchConfig[],
  names: ReadonlyMap<string, string>
): string {
  // Read back after a save that closed them: nothing more closes, so nothing more is sent.
  if (closes?.length === 0) {
    return 'Nobody';
  }
  const among = [...groups.map((id) => names.get(id) ?? 'a group'), ...channels.map(channelWords)];
  if (among.length === 0) {
    return 'Nobody: the monitor sends to no one';
  }
  return `Those told of ${closes?.length === 1 ? 'it' : 'them'}, among ${among.join(', ')}`;
}

/** The name a form would save under is taken by another monitor. */
function nameTakenError(name: string, otherNames: ReadonlySet<string> | null): string | null {
  return otherNames?.has(name) ? `A monitor named “${name}” already exists` : null;
}

function noGroupError(mode: Mode): string {
  return mode === 'edit'
    ? 'Add at least one notification group before saving'
    : 'Add at least one notification group before creating the monitor';
}

/**
 * "Clears after" goes out only when it differs from what the server would keep: an edit sends it
 * when it changed, a new monitor or a copy when it is not the server's 0.
 */
function clearsAfterPayload(
  mode: Mode,
  recovery: number,
  savedRecovery: number
): { recoveryForSeconds?: number } {
  const kept = mode === 'edit' ? savedRecovery : 0;
  return recovery !== kept ? { recoveryForSeconds: recovery } : {};
}

function validLimit(text: string): number | null {
  const value = Number(text);
  return text.trim() !== '' && Number.isFinite(value) ? value : null;
}

/**
 * The Limit as it reads while its text is not a number, blank or what was typed: a change, so
 * leaving asks; the preview keeps the last number. Null while it is a number.
 */
function typedLimitWords(text: string): string | null {
  if (validLimit(text) !== null) {
    return null;
  }
  const typed = text.trim();
  return typed ? `“${typed}”, not a number` : 'blank';
}

function limitError(text: string): string | null {
  if (validLimit(text) !== null) {
    return null;
  }
  return text.trim() ? 'The limit must be a number' : 'Enter a limit';
}

/** Open now and After saving, under the preview while editing. */
function OpenFiringsNote({
  open,
  closes,
}: {
  open: FormContext['open'];
  closes: readonly MonitorFiringListItem[];
}) {
  if (!open) {
    return null;
  }
  if (open.failed) {
    return (
      <p role="alert" className="text-ink m-0 mt-4 flex items-center gap-2 text-[12px]">
        Could not read its open firings
        <button
          type="button"
          onClick={open.retry}
          className={cn(
            'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 underline underline-offset-2',
            focusRing
          )}
        >
          Try again
        </button>
      </p>
    );
  }
  if (!open.firings || open.firings.length === 0) {
    return null;
  }
  return (
    <dl className="m-0 mt-4 grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-[12px]">
      <dt className="text-ink-mid">Open now</dt>
      <dd className="text-ink m-0 min-w-0 break-words">{firingsWords(open.firings)}</dd>
      <dt className="text-ink-mid">After saving</dt>
      <dd className="text-ink m-0">{afterSavingWords(open.firings.length, closes.length)}</dd>
    </dl>
  );
}

function closesWords(closes: readonly MonitorFiringListItem[] | null): string {
  if (!closes) {
    return 'Each open firing grouped differently';
  }
  return closes.length > 0 ? firingsWords(closes, 'open firing') : 'No open firings';
}

/** "Save changes to X?" when the save closes open firings. */
function SaveDialog({
  open,
  onOpenChange,
  name,
  changes,
  closes,
  allClear,
  cadenceSeconds,
  onConfirm,
  pending,
  error,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  name: string;
  changes: readonly FieldReading[];
  /** The firings the save closes; null when they could not be counted. */
  closes: readonly MonitorFiringListItem[] | null;
  /** Who can hear the all-clear for them (`allClearWords`). */
  allClear: string;
  cadenceSeconds: number | null;
  onConfirm: () => void;
  pending: boolean;
  error: string | null;
}) {
  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={`Save changes to ${name}?`}
      facts={[
        {
          label: 'Changes',
          // None once a save that went through but answered with an error has been read back.
          value:
            changes.length > 0
              ? changes
                  .map((change) => `${change.label}: ${change.was} to ${change.now}`)
                  .join('. ')
              : 'None',
        },
        { label: 'Closes', value: closesWords(closes) },
        { label: 'All-clear to', value: allClear },
        ...(cadenceSeconds
          ? [{ label: 'Next check', value: `Within ${durationWords(cadenceSeconds)}` }]
          : []),
      ]}
      confirmLabel={
        closes && closes.length > 0
          ? `Save and close ${countWords(closes.length, 'firing')}`
          : 'Save changes'
      }
      onConfirm={onConfirm}
      pending={pending}
      error={error ?? undefined}
    />
  );
}

/** Saving, leaving and asking: what both forms share. */
function useFormFlow(mode: Mode, ctx: FormContext, changes: readonly FieldReading[]) {
  const { create, update, refresh, signal } = ctx.adapter.useSave();
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [ask, setAsk] = useState<'save' | 'leave' | null>(null);
  const [tried, setTried] = useState(false);
  const edited = mode === 'edit' && changes.length > 0;
  // Where Discard changes goes: the back link's page, or wherever the person was going.
  const leaveTo = useRef<LeaveTarget>({ to: ctx.back.to });

  // Leaving an edit with changes asks first, wherever it starts: Cancel, the back link, a link in
  // the app (the sidebar's), a Search result, signing out, the browser's
  // Back or Forward. A save in flight can't be taken back, so nothing leaves or discards until it
  // answers.
  const leaveFor = useLeaveGuard(edited || saving, (target) => {
    if (!savingRef.current && edited) {
      leaveTo.current = target;
      setAsk('leave');
    }
  });
  const leave = () => {
    setAsk(null);
    leaveFor(leaveTo.current);
  };
  const cancel = () => {
    if (savingRef.current || signal?.aborted) {
      return;
    }
    leaveTo.current = { to: ctx.back.to };
    if (edited) {
      setAsk('leave');
      return;
    }
    leave();
  };
  /** Sends one save at a time; the lists it touched refresh whether it worked or not. */
  const run = async (send: () => Promise<string | null>, touched: string[] | undefined) => {
    if (savingRef.current || signal?.aborted) {
      return;
    }
    savingRef.current = true;
    setSaving(true);
    setError(null);
    try {
      const next = await send();
      if (signal?.aborted) return;
      setAsk(null);
      if (next) {
        // Saved, so nothing is lost: the page leaves without asking.
        leaveFor({ to: next });
      }
    } catch (exc) {
      if (signal?.aborted) return;
      const message = extractCreateErrorMessage(exc);
      setError(message);
      toast.error(message);
    } finally {
      savingRef.current = false;
      setSaving(false);
      if (!signal?.aborted) void refresh(touched);
    }
  };
  const back: PageBack = { label: ctx.back.label, onClick: cancel };
  return {
    create,
    update,
    saving,
    error,
    setError,
    ask,
    setAsk,
    tried,
    setTried,
    leave,
    cancel,
    run,
    back,
  };
}

function startingForm(
  mode: Mode,
  templates: TemplateMeta[],
  monitor: Monitor | null,
  saved: SavedDelivery
): FormState {
  if (!monitor) {
    return initialState(templates);
  }
  // The form sends to groups only: "No outbound delivery" is not offered.
  const hydrated = { ...hydrateFormFromMonitor(monitor, templates), pollingOnly: false };
  if (mode === 'duplicate') {
    // A copy keeps the rule and its groups; its own channels and labels stay with the original.
    return { ...hydrated, name: duplicateName(monitor.name), enabled: true, dispatchConfigs: [] };
  }
  // The rows as read, so a save sends the channels back as they were (`deliveryUpdate`).
  return { ...hydrated, dispatchConfigs: saved.rows.map((item) => item.row) };
}

/** Templates whose scope only fans out or covers all. */
const SCOPE_WITHOUT_VALUES = new Set(['deprecated_model_usage']);

function measureWords(t: TemplateMeta, form: FormState): string {
  const parts = [t.label];
  for (const field of t.paramFields) {
    const value = form.templateParams[field.key];
    if (field.type === 'select' && value) {
      parts.push(field.options?.find((option) => option.value === value)?.label ?? value);
    } else if (value?.trim()) {
      parts.push(value.trim());
    }
  }
  const scope = t.scope;
  const scopeValue = scope ? form.templateParams[scope.paramKey] : undefined;
  if (scopeValue && scopeValue !== SCOPE_ACROSS_ALL && scopeValue !== SCOPE_FAN_OUT) {
    parts.push(`for ${scopeValue}`);
  }
  return parts.join(', ');
}

function forEachWords(t: TemplateMeta, form: FormState): string {
  if (t.fixedRule && t.groupNoun) {
    return `each ${t.groupNoun}`;
  }
  return isGrouped(t, form) && t.groupNoun ? `each ${t.groupNoun}` : 'everything together';
}

function templateReadings(
  t: TemplateMeta,
  form: FormState,
  recovery: number,
  names: ReadonlyMap<string, string>
): Readings {
  return {
    measure: measureWords(t, form),
    value: `${form.threshold.value}${t.unitSuffix ? ` ${t.unitSuffix}` : ''}`,
    op: COMPARATOR_WORDS[form.threshold.comparator],
    hold: holdWords(form.forSeconds),
    every: durationWords(form.cadenceSeconds),
    win: durationWords(form.evaluationWindowSeconds),
    each: forEachWords(t, form),
    clear: holdWords(recovery),
    nodata: noDataWords({
      behavior: form.noDataBehavior,
      thresholdSeconds: form.noDataThresholdSeconds,
    }),
    sev: SEVERITY_WORDS[form.severity],
    groups: sendsToWords(form.notificationGroupIds, names, form.dispatchConfigs),
    name: form.name.trim() || suggestSavedName(t, form),
    desc: form.description.trim() || 'None',
  };
}

/**
 * The form for a monitor built from a template: a new monitor (Start from Blank or a preset),
 * a duplicate of a template monitor, or a template monitor being edited. A new monitor or a
 * duplicate saves the server's expansion of the form as a condition.
 */
export function TemplateMonitorForm({
  mode,
  templates,
  monitor,
  ctx,
}: {
  mode: Mode;
  templates: TemplateMeta[];
  /** The monitor being edited, or the one being duplicated. */
  monitor: Monitor | null;
  ctx: FormContext;
}) {
  const { Preview: MonitorBacktestPanel, monitorHref } = ctx.adapter;
  const [saved] = useState(() => savedDeliveryFrom(monitor?.deliveryConfigs ?? []));
  const { ValueCombobox: MonitorValueCombobox, extraPreset } = ctx.adapter;
  const [form, setForm] = useState<FormState>(() => startingForm(mode, templates, monitor, saved));
  const [opened] = useState(form);
  const [picked, setPicked] = useState(mode !== 'new');
  const [startFrom, setStartFrom] = useState<string | null>(null);
  const [limitText, setLimitText] = useState(() => String(form.threshold.value));
  const savedRecovery = mode === 'new' ? 0 : (monitor?.recoveryForSeconds ?? 0);
  const [recovery, setRecovery] = useState(savedRecovery);

  const template = templates.find((t) => t.id === form.templateId) ?? templates[0];
  const presetMode = mode !== 'edit';
  const backtestRequest = useMemo(
    () => (picked ? templateBacktestRequest(template, form) : null),
    [picked, template, form]
  );
  const presetRequest = useMemo(
    () => (presetMode && backtestRequest ? presetExpansionRequest(template, form) : null),
    [presetMode, backtestRequest, template, form]
  );
  const expansion = ctx.adapter.usePresetExpansion(presetRequest);

  const openedTemplate = templates.find((t) => t.id === opened.templateId) ?? templates[0];
  // The limit field shows only for a template with a limit to pick.
  const typedLimit = picked && !template.fixedRule ? typedLimitWords(limitText) : null;
  const readings = templateReadings(template, form, recovery, ctx.groupNames);
  const { was, changes } = compare(
    mode === 'edit'
      ? templateReadings(openedTemplate, opened, savedRecovery, ctx.groupNames)
      : null,
    typedLimit ? { ...readings, value: typedLimit } : readings
  );
  const flow = useFormFlow(mode, ctx, changes);
  const patch = (next: Partial<FormState>) => setForm((s) => ({ ...s, ...next }));
  const setParam = (key: string, value: string) =>
    setForm((s) => ({ ...s, templateParams: { ...s.templateParams, [key]: value } }));
  const pickTemplate = (id: string, from: string | null) => {
    const t = templates.find((x) => x.id === id) ?? templates[0];
    const next = formWithTemplate(form, t);
    setForm(next);
    setLimitText(String(next.threshold.value));
    setPicked(true);
    setStartFrom(from);
  };
  const startBlank = () => {
    const blank = initialState(templates);
    setForm(blank);
    setLimitText(String(blank.threshold.value));
    setPicked(false);
    setStartFrom(null);
  };

  const groupByKeysAfter = deriveScopeAndParams(template, form).groupByKeys;
  const openFirings = ctx.open?.firings ?? null;
  const closes = openFirings ? firingsClosedBySave(openFirings, groupByKeysAfter) : null;
  const groupingChanged =
    groupByKeysAfter.join('\u0000') !==
    deriveScopeAndParams(openedTemplate, opened).groupByKeys.join('\u0000');
  const nameNow = form.name.trim() || (picked ? suggestSavedName(template, form) : '');
  const nameError = picked ? nameTakenError(nameNow, ctx.otherNames) : null;
  const groupError =
    flow.tried && form.notificationGroupIds.length === 0 ? noGroupError(mode) : null;

  const submit = (confirmed: boolean) => {
    if (ctx.readOnly || !picked) {
      return;
    }
    flow.setTried(true);
    if (!backtestRequest || validLimit(limitText) === null) {
      flow.setError('Fill in the required template fields first');
      return;
    }
    if (form.notificationGroupIds.length === 0 || nameError) {
      return;
    }
    const asks = closes ? closes.length > 0 : groupingChanged;
    if (mode === 'edit' && !confirmed && asks) {
      flow.setAsk('save');
      return;
    }
    const presetSource = presetMode ? expansion.expansion : null;
    if (presetMode && !presetSource) {
      flow.setError(
        expansion.error
          ? `Couldn’t build this preset’s condition: ${expansion.error}`
          : 'Wait for the preset’s condition to finish building'
      );
      return;
    }
    const payload = templateMonitorPayload(
      template,
      form,
      backtestRequest.sourceConfig,
      mode === 'edit' ? saved : undefined
    );
    const clears = clearsAfterPayload(mode, recovery, savedRecovery);
    void flow.run(
      async () => {
        if (mode === 'edit' && monitor) {
          await flow.update(monitor.id, { ...payload, ...clears });
          toast.success(`Saved "${payload.name}"`);
          return monitorHref(monitor.id);
        }
        const data = presetSource ? presetMonitorPayload(payload, presetSource) : payload;
        const response = await flow.create({ ...data, ...clears });
        toast.success(`Created "${payload.name}"`);
        return response?.id ? monitorHref(response.id) : '/monitors';
      },
      mode === 'edit' && monitor ? [monitor.id] : undefined
    );
  };

  const scope = template.scope;
  const scoped = Boolean(scope && template.naturalGroupBy);
  const grouped = isGrouped(template, form);
  const startChoices = mode === 'new' ? templates : [];
  const measureChoices = templates.map((t) => ({ value: t.id, label: t.label }));
  const textParams = template.paramFields.filter((field) => field.type !== 'select');

  let preview: ReactNode;
  if (!picked) {
    preview = <MonitorBacktestPanel request={null} emptyMessage="Pick what to measure" />;
  } else if (presetMode) {
    preview = (
      <MonitorBacktestPanel
        request={presetBacktestRequest(expansion, backtestRequest)}
        emptyMessage={
          template.fixedRule && !backtestRequest
            ? 'Choose a service and environment to preview matching health reports.'
            : presetBacktestWaiting(expansion)
        }
        showTuningHint={!template.fixedRule}
      />
    );
  } else {
    preview = <MonitorBacktestPanel request={backtestRequest} />;
  }

  const fields = (
    <>
      {mode === 'new' ? (
        <FieldRow label="Start from">
          <div role="group" aria-label="Start from" className="flex flex-wrap gap-1.5">
            {[{ id: null, label: 'Blank' }, ...startChoices].map((choice) => {
              const pressed = choice.id === null ? !picked : startFrom === choice.id;
              return (
                <button
                  key={choice.id ?? 'blank'}
                  type="button"
                  aria-pressed={pressed}
                  onClick={() =>
                    choice.id === null ? startBlank() : pickTemplate(choice.id, choice.id)
                  }
                  className={cn(
                    'border-edge text-ink hover:bg-fill-hover inline-flex h-7 cursor-pointer items-center rounded-[6px] border bg-transparent px-2.5 text-[12px] disabled:cursor-default disabled:opacity-60',
                    pressed && 'bg-fill-selected font-medium',
                    focusRing
                  )}
                >
                  {choice.label}
                </button>
              );
            })}
            {extraPreset && (
              <Link
                to={extraPreset.href}
                className={cn(
                  'border-edge text-ink hover:bg-fill-hover inline-flex h-7 items-center rounded-[6px] border bg-transparent px-2.5 text-[12px] no-underline',
                  focusRing
                )}
              >
                {extraPreset.label}
              </Link>
            )}
          </div>
        </FieldRow>
      ) : null}
      <FieldRow label="Measures">
        <ChoiceMenu
          label="Measures"
          value={picked ? template.id : ''}
          placeholder="Pick what to measure"
          choices={measureChoices}
          onChange={(id) => pickTemplate(id, null)}
        />
        {picked
          ? template.paramFields
              .filter((field) => field.type === 'select' && field.options?.length)
              .map((field) => (
                <ChoiceMenu
                  key={field.key}
                  label={field.label}
                  value={
                    form.templateParams[field.key] ||
                    field.defaultValue ||
                    field.options?.[0]?.value ||
                    ''
                  }
                  choices={field.options ?? []}
                  onChange={(value) => setParam(field.key, value)}
                />
              ))
          : null}
        {picked && scope && scoped && !grouped && !SCOPE_WITHOUT_VALUES.has(template.id) ? (
          <>
            <span className="text-ink-mid">for</span>
            <MonitorValueCombobox
              source={{ kind: scope.valueSource }}
              value={form.templateParams[scope.paramKey] ?? SCOPE_ACROSS_ALL}
              onChange={(value) => setParam(scope.paramKey, value)}
              placeholder={scope.placeholder}
              pinnedOptions={[{ value: SCOPE_ACROSS_ALL, label: scope.acrossAllLabel }]}
              className="border-edge h-7 w-auto min-w-[9rem] rounded-[6px] text-[12px]"
            />
          </>
        ) : null}
        <WasMeasure was={was.measure} />
      </FieldRow>
      {picked
        ? textParams.map((field) => (
            <FieldRow key={field.key} label={field.label}>
              <FieldInput
                aria-label={field.label}
                value={form.templateParams[field.key] ?? ''}
                onChange={(event) => setParam(field.key, event.target.value)}
                className="w-full max-w-[320px]"
              />
              {field.helpText ? (
                <InfoMark label={`About ${field.label.toLowerCase()}`}>{field.helpText}</InfoMark>
              ) : null}
            </FieldRow>
          ))
        : null}
      {picked ? (
        <>
          <RuleRows
            threshold={
              template.fixedRule
                ? { text: template.fixedRule }
                : {
                    value: form.threshold.comparator,
                    onChange: (comparator) =>
                      patch({ threshold: { ...form.threshold, comparator } }),
                  }
            }
            limitText={limitText}
            limitError={typedLimit ? limitError(limitText) : null}
            onLimitText={(text) => {
              setLimitText(text);
              const value = validLimit(text);
              if (value !== null) {
                patch({ threshold: { ...form.threshold, value } });
              }
            }}
            unit={template.unitSuffix ?? ''}
            hold={{ value: form.forSeconds, onChange: (forSeconds) => patch({ forSeconds }) }}
            opened={{
              op: opened.threshold.comparator,
              hold: opened.forSeconds,
              every: opened.cadenceSeconds,
              win: opened.evaluationWindowSeconds,
              clear: savedRecovery,
              nodata: {
                behavior: opened.noDataBehavior,
                thresholdSeconds: opened.noDataThresholdSeconds,
              },
            }}
            every={{
              value: form.cadenceSeconds,
              onChange: (cadenceSeconds) => patch({ cadenceSeconds }),
            }}
            window={{
              value: form.evaluationWindowSeconds,
              onChange: (evaluationWindowSeconds) => patch({ evaluationWindowSeconds }),
            }}
            forEach={
              scope && scoped
                ? {
                    value: grouped ? SCOPE_FAN_OUT : SCOPE_ACROSS_ALL,
                    onChange: (value) => setParam(scope.paramKey, value),
                    choices: [
                      { value: SCOPE_ACROSS_ALL, label: 'everything together' },
                      { value: SCOPE_FAN_OUT, label: `each ${template.groupNoun ?? 'group'}` },
                    ],
                  }
                : { text: forEachWords(template, form) }
            }
            clear={{
              value: recovery,
              onChange: setRecovery,
              word: clearsWord(template.fixedRule ? null : form.threshold.comparator),
            }}
            noData={
              template.fixedRule
                ? null
                : {
                    value: {
                      behavior: form.noDataBehavior,
                      thresholdSeconds: form.noDataThresholdSeconds,
                    },
                    onChange: (setting) =>
                      patch({
                        noDataBehavior: setting.behavior,
                        noDataThresholdSeconds: setting.thresholdSeconds,
                      }),
                  }
            }
            severity={form.severity}
            onSeverity={(severity) => patch({ severity })}
            was={was}
          />
          <FieldRow label="Sends to">
            <MonitorDestinations
              adapter={ctx.adapter}
              groupIds={form.notificationGroupIds}
              onGroupIds={(notificationGroupIds) => patch({ notificationGroupIds })}
              channels={form.dispatchConfigs}
              onChannels={(dispatchConfigs: DispatchConfig[]) => patch({ dispatchConfigs })}
              error={groupError}
              was={was.groups ?? ''}
              disabled={flow.saving || ctx.readOnly !== null}
            />
          </FieldRow>
          <IdentityRows
            name={form.name}
            namePlaceholder={mode === 'edit' ? undefined : suggestSavedName(template, form)}
            onName={(name) => patch({ name })}
            nameError={nameError}
            description={form.description}
            onDescription={(description) => patch({ description })}
            readsAs={suggestSavedDescription(template, form)}
            was={was}
          />
        </>
      ) : null}
    </>
  );

  return (
    <FormLayout
      title={mode === 'edit' ? 'Edit monitor' : 'New monitor'}
      back={flow.back}
      readOnly={ctx.readOnly}
      submitLabel={mode === 'edit' ? 'Save changes' : 'Create monitor'}
      onSubmit={() => submit(false)}
      onCancel={flow.cancel}
      saving={flow.saving}
      submitDisabled={!picked || nameError !== null}
      error={flow.error}
      stale={ctx.stale}
      fields={fields}
      preview={
        <>
          {preview}
          <OpenFiringsNote open={ctx.open} closes={closes ?? []} />
        </>
      }
      dialogs={
        <>
          <LeaveDialog
            open={flow.ask === 'leave'}
            onOpenChange={(open) => flow.setAsk(open ? 'leave' : null)}
            changes={changes}
            onLeave={flow.leave}
          />
          {monitor ? (
            <SaveDialog
              open={flow.ask === 'save'}
              onOpenChange={(open) => flow.setAsk(open ? 'save' : null)}
              name={monitor.name}
              changes={changes}
              closes={closes}
              allClear={allClearWords(
                closes,
                form.notificationGroupIds,
                form.dispatchConfigs,
                ctx.groupNames
              )}
              cadenceSeconds={form.cadenceSeconds}
              onConfirm={() => submit(true)}
              pending={flow.saving}
              error={flow.error}
            />
          ) : null}
        </>
      }
    />
  );
}

function WasMeasure({ was }: { was: string | undefined }) {
  return was ? <span className="text-ink-mid text-[11px]">was {was}</span> : null;
}

function conditionReadings(
  doc: ConditionSourceConfig['condition'],
  rule: ConditionRule,
  settings: ConditionSettings,
  forSeconds: number,
  recovery: number,
  names: ReadonlyMap<string, string>
): Readings {
  return {
    measure: JSON.stringify(doc.queries),
    value: rule.threshold
      ? formatConditionValue(rule.threshold.value, rawUnit(doc))
      : describeDetectText(doc),
    op: rule.threshold ? COMPARATOR_WORDS[rule.threshold.comparator] : '',
    hold: holdWords(forSeconds),
    every: rule.cadenceSeconds !== null ? durationWords(rule.cadenceSeconds) : (doc.cadence ?? ''),
    win:
      rule.windowSeconds !== null
        ? durationWords(rule.windowSeconds)
        : (conditionEffectiveWindow(doc) ?? '—'),
    each: forEachConditionWords(doc),
    clear: holdWords(recovery),
    nodata: noDataWords({
      behavior: settings.noDataBehavior,
      thresholdSeconds: settings.noDataThresholdSeconds,
    }),
    sev: SEVERITY_WORDS[settings.severity],
    groups: sendsToWords(settings.notificationGroupIds, names, settings.dispatchConfigs),
    name: settings.name.trim(),
    desc: settings.description.trim() || 'None',
  };
}

/** The unit the condition's compared value is in, as stored ("1", "%", "ms"); null when unknown. */
function rawUnit(doc: ConditionSourceConfig['condition']): string | null {
  const detect = doc.detect;
  const target = 'on' in detect && typeof detect.on === 'string' ? detect.on : null;
  return target ? unitOf(doc, target) : null;
}

/** What follows the limit field: nothing for a plain number or a count, "%" or "/s" or "ms". */
function unitSuffix(raw: string | null): string {
  if (!raw || raw === '1' || raw === '{count}') {
    return '';
  }
  if (raw.startsWith('{count}')) {
    return raw.slice('{count}'.length);
  }
  return raw;
}

function forEachConditionWords(doc: ConditionSourceConfig['condition']): string {
  const keys = conditionGroupKeys(doc);
  return keys.length ? `each ${keys.join(', ')}` : 'everything together';
}

/** A new condition monitor's settings: the given name, warning, and nothing it sends to yet. */
function newConditionSettings(name: string): ConditionSettings {
  return {
    name,
    description: '',
    severity: 'warning',
    pollingOnly: false,
    dispatchConfigs: [],
    notificationGroupIds: [],
    noDataBehavior: NO_DATA_BEHAVIOR_DEFAULT,
    noDataThresholdSeconds: NO_DATA_THRESHOLD_DEFAULT_SECONDS,
  };
}

/**
 * Editing sends the settings and, only when the rule changed, its condition.
 * A duplicate creates a new condition monitor from the form.
 */
export function ConditionMonitorForm({
  mode,
  monitor,
  config,
  name = '',
  ctx,
}: {
  /** `new`: a condition made elsewhere, such as a chart in Explore, with no monitor behind it. */
  mode: Mode;
  /** The monitor being edited or duplicated; none for `new`. */
  monitor: Monitor | null;
  config: ConditionSourceConfig;
  /** For `new`: the name the form opens with. */
  name?: string;
  ctx: FormContext;
}) {
  const { Preview: MonitorBacktestPanel, monitorHref } = ctx.adapter;
  const [saved] = useState(() => savedDeliveryFrom(monitor?.deliveryConfigs ?? []));
  const [settings, setSettings] = useState<ConditionSettings>(() => {
    if (!monitor) {
      return newConditionSettings(name);
    }
    const read = { ...conditionSettingsFrom(monitor, saved), pollingOnly: false };
    return mode === 'duplicate'
      ? { ...read, name: duplicateName(monitor.name), dispatchConfigs: [] }
      : read;
  });
  const [opened] = useState(settings);
  const openedRule = useMemo(() => conditionRuleOf(config.condition), [config]);
  const [rule, setRule] = useState<ConditionRule>(openedRule);
  const [limitText, setLimitText] = useState(() => String(openedRule.threshold?.value ?? ''));
  const savedForSeconds = monitor?.forSeconds ?? 0;
  const [forSeconds, setForSeconds] = useState(savedForSeconds);
  const savedRecovery = monitor?.recoveryForSeconds ?? 0;
  const [recovery, setRecovery] = useState(savedRecovery);
  const doc = useMemo(() => withConditionRule(config.condition, rule), [config, rule]);
  const ruleChanged = doc !== config.condition;

  // The limit field shows only for a rule with one limit.
  const typedLimit = rule.threshold ? typedLimitWords(limitText) : null;
  const readings = conditionReadings(doc, rule, settings, forSeconds, recovery, ctx.groupNames);
  const { was, changes } = compare(
    mode === 'edit'
      ? conditionReadings(
          config.condition,
          openedRule,
          opened,
          savedForSeconds,
          savedRecovery,
          ctx.groupNames
        )
      : null,
    typedLimit ? { ...readings, value: typedLimit } : readings
  );
  const flow = useFormFlow(mode, ctx, changes);
  const patch = (next: Partial<ConditionSettings>) => setSettings((s) => ({ ...s, ...next }));
  const nameNow = settings.name.trim() || (monitor?.name ?? '');
  const nameError = nameTakenError(nameNow, ctx.otherNames);
  const groupError =
    flow.tried && settings.notificationGroupIds.length === 0 ? noGroupError(mode) : null;
  const openFirings = ctx.open?.firings ?? null;
  // Only a new condition makes the server retire groups; its group keys are the condition's.
  let closes: MonitorFiringListItem[] | null = null;
  if (openFirings) {
    closes = ruleChanged ? firingsClosedBySave(openFirings, conditionGroupKeys(doc)) : [];
  }
  const sourceConfig = { condition: doc, preset: config.preset };

  const submit = (confirmed: boolean) => {
    if (ctx.readOnly) {
      return;
    }
    flow.setTried(true);
    if (rule.threshold && validLimit(limitText) === null) {
      flow.setError('Fill in the limit first');
      return;
    }
    if (!nameNow) {
      flow.setError('Name the monitor first');
      return;
    }
    if (settings.notificationGroupIds.length === 0 || nameError) {
      return;
    }
    // Not knowing the open firings (loading, failed, past 2,000) is not knowing there are none.
    const asks = closes ? closes.length > 0 : ruleChanged;
    if (mode === 'edit' && !confirmed && asks) {
      flow.setAsk('save');
      return;
    }
    const clears = clearsAfterPayload(mode, recovery, savedRecovery);
    void flow.run(
      async () => {
        if (mode === 'edit' && monitor) {
          const data: MonitorUpdate = {
            ...conditionSettingsPayload(monitor, settings, saved),
            ...(ruleChanged
              ? {
                  sourceType: 'condition',
                  sourceConfig,
                }
              : {}),
            ...(forSeconds !== savedForSeconds ? { forSeconds } : {}),
            ...clears,
          };
          await flow.update(monitor.id, data);
          toast.success(`Saved "${nameNow}"`);
          return monitorHref(monitor.id);
        }
        const description = settings.description.trim();
        const createSourceConfig = {
          condition: ensurePresentationForCreate(doc, nameNow),
          preset: config.preset,
        };
        const data: MonitorCreate = {
          name: nameNow,
          description: description || null,
          severity: settings.severity,
          sourceType: 'condition',
          sourceConfig: createSourceConfig,
          forSeconds,
          enabled: true,
          labels: {},
          deliveryConfigs: [],
          notificationGroupIds: settings.notificationGroupIds,
          noDataBehavior: settings.noDataBehavior,
          noDataThresholdSeconds: settings.noDataThresholdSeconds,
          ...clears,
        };
        const response = await flow.create(data);
        toast.success(`Created "${nameNow}"`);
        return response?.id ? monitorHref(response.id) : '/monitors';
      },
      mode === 'edit' && monitor ? [monitor.id] : undefined
    );
  };

  const previewRequest: BacktestRequestInput | null = rule.threshold
    ? {
        sourceType: 'condition',
        sourceConfig,
        groupByKeys: conditionGroupKeys(doc),
        threshold: rule.threshold,
        forSeconds,
        backtestWindowDays: 7,
      }
    : null;
  const structql = JSON.stringify(doc, null, 2);
  const unit = unitSuffix(rawUnit(doc));

  const fields = (
    <>
      <FieldRow label="Measures">
        <span className="text-ink-mid inline-flex items-center gap-1.5">
          StructQL
          <InfoMark label="About this condition">
            {mode === 'new'
              ? 'Made from a chart in Explore, so it is read as its document. The fields below change it.'
              : 'No builder can show this condition, so it is read as its document. The fields below change it.'}
          </InfoMark>
        </span>
        <pre
          aria-label="The condition as a StructQL document (JSON)"
          tabIndex={0}
          className={cn(
            'bg-fill-code text-ink m-0 max-h-[320px] w-full overflow-auto rounded-[6px] p-3 font-mono text-[11.5px] leading-[1.5]',
            focusRing
          )}
        >
          {structql}
        </pre>
      </FieldRow>
      <RuleRows
        threshold={
          rule.threshold
            ? {
                value: rule.threshold.comparator,
                onChange: (comparator) =>
                  setRule((r) => ({
                    ...r,
                    threshold: r.threshold ? { ...r.threshold, comparator } : null,
                  })),
              }
            : { text: describeDetectText(doc) }
        }
        limitText={limitText}
        limitError={typedLimit ? limitError(limitText) : null}
        onLimitText={(text) => {
          setLimitText(text);
          const value = validLimit(text);
          if (value !== null) {
            setRule((r) => ({ ...r, threshold: r.threshold ? { ...r.threshold, value } : null }));
          }
        }}
        unit={unit}
        hold={
          config.condition.mode === 'each_new_row'
            ? { text: holdWords(forSeconds) }
            : { value: forSeconds, onChange: setForSeconds }
        }
        opened={{
          op: openedRule.threshold?.comparator,
          hold: savedForSeconds,
          every: openedRule.cadenceSeconds ?? undefined,
          win: openedRule.windowSeconds ?? undefined,
          clear: savedRecovery,
          nodata: {
            behavior: opened.noDataBehavior,
            thresholdSeconds: opened.noDataThresholdSeconds,
          },
        }}
        every={
          rule.cadenceSeconds !== null
            ? {
                value: rule.cadenceSeconds,
                onChange: (cadenceSeconds) => setRule((r) => ({ ...r, cadenceSeconds })),
              }
            : { text: formatConditionDuration(doc.cadence ?? '5m') }
        }
        window={
          rule.windowSeconds !== null
            ? {
                value: rule.windowSeconds,
                onChange: (windowSeconds) => setRule((r) => ({ ...r, windowSeconds })),
              }
            : { text: conditionEffectiveWindow(doc) ?? '—' }
        }
        forEach={{ text: forEachConditionWords(doc) }}
        clear={{
          value: recovery,
          onChange: setRecovery,
          word: clearsWord(rule.threshold?.comparator ?? null),
        }}
        noData={{
          value: {
            behavior: settings.noDataBehavior,
            thresholdSeconds: settings.noDataThresholdSeconds,
          },
          onChange: (setting) =>
            patch({
              noDataBehavior: setting.behavior,
              noDataThresholdSeconds: setting.thresholdSeconds,
            }),
        }}
        severity={settings.severity}
        onSeverity={(severity) => patch({ severity })}
        was={was}
      />
      <FieldRow label="Sends to">
        <MonitorDestinations
          adapter={ctx.adapter}
          groupIds={settings.notificationGroupIds}
          onGroupIds={(notificationGroupIds) => patch({ notificationGroupIds })}
          channels={settings.dispatchConfigs}
          onChannels={(dispatchConfigs) => patch({ dispatchConfigs })}
          error={groupError}
          was={was.groups ?? ''}
          disabled={flow.saving || ctx.readOnly !== null}
        />
      </FieldRow>
      <IdentityRows
        name={settings.name}
        onName={(name) => patch({ name })}
        nameError={nameError}
        description={settings.description}
        onDescription={(description) => patch({ description })}
        readsAs={describeDetectText(doc)}
        was={was}
      />
    </>
  );

  return (
    <FormLayout
      title={mode === 'edit' ? 'Edit monitor' : 'New monitor'}
      back={flow.back}
      readOnly={ctx.readOnly}
      submitLabel={mode === 'edit' ? 'Save changes' : 'Create monitor'}
      onSubmit={() => submit(false)}
      onCancel={flow.cancel}
      saving={flow.saving}
      submitDisabled={nameError !== null}
      error={flow.error}
      stale={ctx.stale}
      fields={fields}
      preview={
        <>
          <MonitorBacktestPanel
            request={previewRequest}
            emptyMessage="No single limit to preview for this condition"
          />
          <OpenFiringsNote open={ctx.open} closes={closes ?? []} />
        </>
      }
      dialogs={
        <>
          <LeaveDialog
            open={flow.ask === 'leave'}
            onOpenChange={(open) => flow.setAsk(open ? 'leave' : null)}
            changes={changes}
            onLeave={flow.leave}
          />
          <SaveDialog
            open={flow.ask === 'save'}
            onOpenChange={(open) => flow.setAsk(open ? 'save' : null)}
            name={monitor?.name ?? nameNow}
            changes={changes}
            closes={closes}
            allClear={allClearWords(
              closes,
              settings.notificationGroupIds,
              settings.dispatchConfigs,
              ctx.groupNames
            )}
            cadenceSeconds={rule.cadenceSeconds}
            onConfirm={() => submit(true)}
            pending={flow.saving}
            error={flow.error}
          />
        </>
      }
    />
  );
}
