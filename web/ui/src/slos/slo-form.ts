import { percentText } from './slo-view';
import { noDataWords, type NoDataSetting } from '../monitors/form/form-fields';
import type { Slo } from '../dashboards/models';
import type { SloCreate } from '../dashboards/models';
import type { SloPreviewRequest } from '../dashboards/models';
import type { SloUpdate } from '../dashboards/models';

export type SloSeverity = 'info' | 'warning' | 'critical';
export type SloWindow = 7 | 30 | 90;

export const SEVERITY_LABELS: Record<SloSeverity, string> = {
  info: 'Info',
  warning: 'Warning',
  critical: 'Critical',
};

/** What the form holds: text as typed, so a half-typed number is kept as it is. */
export type SloDraft = {
  name: string;
  service: string;
  filter: string;
  indicator: 'availability' | 'latency';
  latencyMs: string;
  target: string;
  windowDays: SloWindow;
  fastSeverity: SloSeverity;
  slowSeverity: SloSeverity;
  /** "If data stops": the alerts' no-data behaviour and its wait, kept exactly as saved. */
  noData: NoDataSetting;
  groupIds: string[];
};

/** The longest name an SLO may have, as the server accepts it. */
export const NAME_MAX = 100;
/** The longest filter, counted once trimmed, as it is sent and as the server accepts it. */
export const FILTER_MAX = 1000;
const COPY = ' copy';

export function emptyDraft(): SloDraft {
  return {
    name: '',
    service: '',
    filter: '',
    indicator: 'availability',
    latencyMs: '300',
    target: '99.9',
    windowDays: 30,
    fastSeverity: 'critical',
    slowSeverity: 'warning',
    noData: { behavior: 'alert', thresholdSeconds: 600 },
    groupIds: [],
  };
}

/** The **Duplicate** name: the original's, cut so " copy" still fits in 100 characters. */
export function copyName(name: string): string {
  return `${name.slice(0, NAME_MAX - COPY.length)}${COPY}`;
}

/** The form for an SLO as it is saved, or a copy of it to make another ("… copy"). */
export function draftFromSlo(slo: Slo, copy = false): SloDraft {
  const severity = (kind: 'fast' | 'slow', fallback: SloSeverity): SloSeverity =>
    (slo.alerts.find((alert) => alert.kind === kind)?.severity as SloSeverity | undefined) ??
    fallback;
  return {
    name: copy ? copyName(slo.name) : slo.name,
    service: slo.service,
    filter: slo.filter ?? '',
    indicator: slo.indicator === 'latency' ? 'latency' : 'availability',
    latencyMs: slo.latencyThresholdMs ? String(slo.latencyThresholdMs) : '300',
    target: percentText(slo.targetPercent),
    windowDays: ([7, 30, 90] as const).find((days) => days === slo.windowDays) ?? 30,
    fastSeverity: severity('fast', 'critical'),
    slowSeverity: severity('slow', 'warning'),
    noData: {
      behavior: slo.noDataBehavior ?? 'alert',
      thresholdSeconds: slo.noDataThresholdSeconds ?? 600,
    },
    groupIds: [...(slo.notificationGroupIds ?? [])],
  };
}

/**
 * The name it gets when none is typed: "checkout-api availability", "checkout-api at most 300 ms"
 * (a request of exactly the threshold is good: the server counts `duration > threshold` as bad).
 */
export function autoName(draft: Pick<SloDraft, 'service' | 'indicator' | 'latencyMs'>): string {
  const service = draft.service.trim() || 'SLO';
  return draft.indicator === 'latency'
    ? `${service} at most ${draft.latencyMs.trim() || '300'} ms`
    : `${service} availability`;
}

export type DraftField =
  | 'name'
  | 'service'
  | 'filter'
  | 'latencyMs'
  | 'target'
  | 'windowDays'
  | 'groupIds';
export type DraftErrors = Partial<Record<DraftField, string>>;

/**
 * What the form refuses, before anything is sent. A field left empty is marked only
 * once Create or Save was pressed (`tried`).
 */
export function draftErrors(
  draft: SloDraft,
  { tried, editing }: { tried: boolean; editing: boolean }
): DraftErrors {
  const errors: DraftErrors = {};
  if (draft.name.trim().length > NAME_MAX) {
    errors.name = 'A name can be 100 characters at most.';
  } else if (!draft.name.trim() && autoName(draft).length > NAME_MAX) {
    // Unnamed, it is named after its service, which may be longer than a name can be.
    errors.name = `Named after its service, it would be over ${NAME_MAX} characters. Type a shorter name.`;
  }
  if (!draft.service.trim()) {
    if (tried) {
      errors.service = 'Choose the service it counts.';
    }
  } else if (draft.service.trim().length > 255) {
    errors.service = 'A service name can be 255 characters at most.';
  }
  if (draft.filter.trim().length > FILTER_MAX) {
    errors.filter = `A filter can be ${FILTER_MAX.toLocaleString('en-US')} characters at most.`;
  }
  const target = draft.target.trim();
  const value = Number(target);
  if (!target) {
    if (tried) {
      errors.target = 'An SLO needs a target.';
    }
  } else if (!Number.isFinite(value) || value <= 0) {
    errors.target = 'The target is a percentage, such as 99.9.';
  } else if (value >= 100) {
    errors.target = 'A target of 100% leaves no budget. Use a number below 100.';
  } else if (!/^\d+(\.\d{1,3})?$/.test(target)) {
    errors.target = 'Use at most three decimals, such as 99.95.';
  }
  if (draft.indicator === 'latency') {
    const ms = draft.latencyMs.trim();
    if (!/^\d+$/.test(ms) || Number(ms) < 1 || Number(ms) > 60000) {
      if (ms || tried) {
        errors.latencyMs = 'From 1 to 60,000 ms.';
      }
    }
    if (draft.windowDays === 90) {
      errors.windowDays = 'A latency SLO reads raw spans, kept 30 days: use 7 or 30 days.';
    }
  }
  if (draft.groupIds.length === 0 && tried) {
    errors.groupIds = `Add at least one notification group before ${editing ? 'saving' : 'creating the SLO'}.`;
  } else if (draft.groupIds.length > 10) {
    errors.groupIds = 'An SLO sends to 10 groups at most.';
  }
  return errors;
}

/** True when the form can be sent: no error now, and nothing required left empty. */
export function draftReady(draft: SloDraft, editing: boolean): boolean {
  return Object.keys(draftErrors(draft, { tried: true, editing })).length === 0;
}

function definition(draft: SloDraft) {
  const latency = draft.indicator === 'latency';
  return {
    service: draft.service.trim(),
    filter: draft.filter.trim() || null,
    indicator: draft.indicator,
    latencyThresholdMs: latency ? Number(draft.latencyMs.trim()) : null,
    targetPercent: Number(draft.target.trim()),
  };
}

function noDataFields(draft: SloDraft) {
  return {
    noDataBehavior: draft.noData.behavior,
    noDataThresholdSeconds: draft.noData.thresholdSeconds,
  };
}

/** Whether two no-data settings differ; keeping the last state ignores the wait. */
function noDataDiffers(a: NoDataSetting, b: NoDataSetting): boolean {
  return (
    a.behavior !== b.behavior ||
    (a.behavior !== 'ignore' && a.thresholdSeconds !== b.thresholdSeconds)
  );
}

export function toCreate(draft: SloDraft): SloCreate {
  return {
    ...definition(draft),
    name: draft.name.trim() || autoName(draft),
    windowDays: draft.windowDays,
    fastBurnSeverity: draft.fastSeverity,
    slowBurnSeverity: draft.slowSeverity,
    ...noDataFields(draft),
    notificationGroupIds: draft.groupIds,
  };
}

/** Only what changed, so a save never rewrites a field nobody touched. */
export function toUpdate(draft: SloDraft, saved: SloDraft): SloUpdate {
  const now = toCreate(draft);
  const was = toCreate(saved);
  const update: SloUpdate = {};
  if (now.name !== was.name) {
    update.name = now.name;
  }
  if (now.service !== was.service) {
    update.service = now.service;
  }
  if (now.filter !== was.filter) {
    update.filter = now.filter;
  }
  // What is good is one choice, its indicator and its threshold, sent together: the server clears
  // the threshold of an availability SLO, so a threshold sent alone could land on another
  // person's indicator and be dropped.
  if (
    now.indicator !== was.indicator ||
    (now.latencyThresholdMs ?? null) !== (was.latencyThresholdMs ?? null)
  ) {
    update.indicator = now.indicator;
    if (now.latencyThresholdMs !== null && now.latencyThresholdMs !== undefined) {
      update.latencyThresholdMs = now.latencyThresholdMs;
    }
  }
  if (now.targetPercent !== was.targetPercent) {
    update.targetPercent = now.targetPercent;
  }
  if (now.windowDays !== was.windowDays) {
    update.windowDays = now.windowDays;
  }
  if (now.fastBurnSeverity !== was.fastBurnSeverity) {
    update.fastBurnSeverity = now.fastBurnSeverity;
  }
  if (now.slowBurnSeverity !== was.slowBurnSeverity) {
    update.slowBurnSeverity = now.slowBurnSeverity;
  }
  if (noDataDiffers(draft.noData, saved.noData)) {
    Object.assign(update, noDataFields(draft));
  }
  if (now.notificationGroupIds.join() !== was.notificationGroupIds.join()) {
    update.notificationGroupIds = now.notificationGroupIds;
  }
  return update;
}

/** What the preview reads: the definition, once every field it needs is valid; else null. */
export function previewRequest(draft: SloDraft): SloPreviewRequest | null {
  const errors = draftErrors(draft, { tried: true, editing: false });
  if (errors.service || errors.filter || errors.target || errors.latencyMs || errors.windowDays) {
    return null;
  }
  return definition(draft);
}

export type DraftChange = { label: string; was: string; now: string };

/** Each field in words, as "was …" and the Leave dialog say it. */
export function draftWords(
  draft: SloDraft,
  groupName: (id: string) => string
): Record<string, { label: string; text: string }> {
  return {
    name: { label: 'Name', text: draft.name.trim() || autoName(draft) },
    service: { label: 'Counts requests to', text: draft.service.trim() },
    filter: { label: 'Where', text: draft.filter.trim() || 'every request' },
    good: {
      label: 'Good when',
      text: draft.indicator === 'latency' ? `at most ${draft.latencyMs.trim()} ms` : 'it succeeds',
    },
    target: { label: 'Target', text: `${draft.target.trim()}% over ${draft.windowDays} days` },
    fast: { label: 'Fast burn', text: SEVERITY_LABELS[draft.fastSeverity] },
    slow: { label: 'Slow burn', text: SEVERITY_LABELS[draft.slowSeverity] },
    noData: { label: 'If data stops', text: noDataWords(draft.noData) },
    groups: {
      label: 'Sends to',
      text: draft.groupIds.map(groupName).join(', ') || 'No group',
    },
  };
}

function groupCount(count: number): string {
  return `${count} ${count === 1 ? 'group' : 'groups'}`;
}

/**
 * What a save would change, in words, in the form's order: the fields {@link toUpdate} would send,
 * decided from values and ids, never from the words (two groups can read like one).
 */
export function draftChanges(
  draft: SloDraft,
  saved: SloDraft | null,
  groupName: (id: string) => string
): DraftChange[] {
  if (!saved) {
    return [];
  }
  const changed = new Set(updateKeys(toUpdate(draft, saved)).map((key) => WORDS_OF[key]));
  const now = draftWords(draft, groupName);
  const was = draftWords(saved, groupName);
  return Object.keys(now).flatMap((key) => {
    if (!changed.has(key)) {
      return [];
    }
    if (now[key].text !== was[key].text) {
      return [{ label: now[key].label, was: was[key].text, now: now[key].text }];
    }
    // Other groups with the same names: say how many, or that they are others.
    const counts = draft.groupIds.length !== saved.groupIds.length;
    return [
      {
        label: now[key].label,
        was: counts ? `${was[key].text} (${groupCount(saved.groupIds.length)})` : was[key].text,
        now: counts
          ? `${now[key].text} (${groupCount(draft.groupIds.length)})`
          : `${now[key].text} (other groups of the same names)`,
      },
    ];
  });
}

/** "2% of the budget in 1 hour": the share of the window's budget an alert's rate uses. */
export function alertShareText(rate: number, hours: number, windowDays: number): string {
  const share = ((rate * hours) / (windowDays * 24)) * 100;
  const rounded = share >= 10 ? Math.round(share) : Number(share.toFixed(1));
  return `${rounded}% of the budget in ${hours === 1 ? '1 hour' : `${hours} hours`}`;
}

/** How what the SLO counts changes with the draft: service, filter, what is good. */
export function countingChanged(draft: SloDraft, saved: SloDraft | null): boolean {
  if (!saved) {
    return false;
  }
  const a = definition(draft);
  const b = definition(saved);
  return (
    a.service !== b.service ||
    a.filter !== b.filter ||
    a.indicator !== b.indicator ||
    a.latencyThresholdMs !== b.latencyThresholdMs
  );
}

type UpdateKey = keyof SloUpdate;

/**
 * The draft fields behind each field a save sends. What is good is one choice: its indicator and
 * the threshold as typed go together.
 */
const DRAFT_KEYS: Partial<Record<UpdateKey, ReadonlyArray<keyof SloDraft>>> = {
  name: ['name'],
  service: ['service'],
  filter: ['filter'],
  indicator: ['indicator', 'latencyMs'],
  latencyThresholdMs: ['indicator', 'latencyMs'],
  targetPercent: ['target'],
  windowDays: ['windowDays'],
  fastBurnSeverity: ['fastSeverity'],
  slowBurnSeverity: ['slowSeverity'],
  noDataBehavior: ['noData'],
  noDataThresholdSeconds: ['noData'],
  notificationGroupIds: ['groupIds'],
};

/** The {@link draftWords} entry each field a save sends is said in. */
const WORDS_OF: Partial<Record<UpdateKey, string>> = {
  name: 'name',
  service: 'service',
  filter: 'filter',
  indicator: 'good',
  latencyThresholdMs: 'good',
  targetPercent: 'target',
  windowDays: 'target',
  fastBurnSeverity: 'fast',
  slowBurnSeverity: 'slow',
  noDataBehavior: 'noData',
  noDataThresholdSeconds: 'noData',
  notificationGroupIds: 'groups',
};

function updateKeys(update: SloUpdate): UpdateKey[] {
  return (Object.keys(update) as UpdateKey[]).filter((key) => update[key] !== undefined);
}

/** The {@link draftWords} entry of each choice a save sends, as one value: a clash is per choice. */
function choices(update: SloUpdate): Map<string, string> {
  const parts = new Map<string, Record<string, unknown>>();
  for (const key of updateKeys(update)) {
    const words = WORDS_OF[key] ?? key;
    // Target and window are two choices said in one line; what is good is one choice of two fields.
    const choice = key === 'targetPercent' || key === 'windowDays' ? key : words;
    parts.set(choice, { ...parts.get(choice), [key]: update[key] });
  }
  return new Map([...parts].map(([choice, value]) => [choice, JSON.stringify(value)]));
}

/**
 * The fields the person changed since the form opened (`base`) that were also saved elsewhere
 * meanwhile (`fresh`), to another value: saving now would write over them. What is good counts as
 * one field, so a threshold changed here and an indicator changed elsewhere clash. As
 * {@link draftWords} keys, in the form's order.
 */
export function changedMeanwhile(draft: SloDraft, base: SloDraft, fresh: SloDraft): string[] {
  const mine = choices(toUpdate(draft, base));
  const theirs = choices(toUpdate(fresh, base));
  const clashing = new Set(
    [...mine]
      .filter(([choice, value]) => theirs.has(choice) && theirs.get(choice) !== value)
      .map(([choice]) => WORDS_OF[choice as UpdateKey] ?? choice)
  );
  return Object.keys(draftWords(fresh, () => '')).filter((key) => clashing.has(key));
}

/**
 * The SLO as saved now (`fresh`), with the person's own changes since the form opened (`base`)
 * kept on top: the fields they did not touch take what was saved elsewhere. A threshold the
 * person typed stays while the SLO as saved has none (an availability SLO's `latencyMs` is only
 * the form's starting value), so what was typed is kept until it is changed.
 */
export function rebaseDraft(draft: SloDraft, base: SloDraft, fresh: SloDraft): SloDraft {
  const next: SloDraft = { ...fresh, groupIds: [...fresh.groupIds] };
  if (fresh.indicator !== 'latency') {
    next.latencyMs = draft.latencyMs;
  }
  for (const key of updateKeys(toUpdate(draft, base))) {
    for (const field of DRAFT_KEYS[key] ?? []) {
      Object.assign(next, { [field]: draft[field] });
    }
  }
  return next;
}
