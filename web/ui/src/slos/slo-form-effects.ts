import { budgetView, burnText } from './slo-view';
import { isFiringNow } from '../monitors/firings/firings-view';
import { durationWords, utcClock } from '../monitors/shared/time';
import { refusalCode, refusalText } from './slo-data';
import { failedAnswer } from './source';
import { countingChanged, type DraftErrors, type SloDraft } from './slo-form';
import type { SloDetail } from '../dashboards/models';
import type { SloPreviewFiring } from '../dashboards/models';

export type FieldKey = keyof DraftErrors | 'filter' | 'form';
export type ServerError = { field: FieldKey; text: string };

/** The form field each field of a create or change is, as the request body names it. */
const BODY_FIELDS = new Map<string, FieldKey>([
  ['name', 'name'],
  ['service', 'service'],
  ['filter', 'filter'],
  ['latencyThresholdMs', 'latencyMs'],
  ['targetPercent', 'target'],
  ['windowDays', 'windowDays'],
  ['notificationGroupIds', 'groupIds'],
]);

/**
 * A request the API's schema refused (422, FastAPI's list of `{ loc, msg }`): the first problem,
 * under the field it names, in the schema's words. Null for any other answer.
 */
function schemaRefusal(error: unknown): ServerError | null {
  const answer = failedAnswer(error);
  if (answer?.status !== 422) {
    return null;
  }
  const detail: unknown = (answer.data as { detail?: unknown } | undefined)?.detail;
  if (!Array.isArray(detail)) {
    return null;
  }
  for (const problem of detail as Array<{ loc?: unknown; msg?: unknown }>) {
    const loc = Array.isArray(problem.loc) ? problem.loc : [];
    const field = loc.map((part) => BODY_FIELDS.get(String(part))).find(Boolean);
    const msg = typeof problem.msg === 'string' && problem.msg.trim() ? problem.msg.trim() : null;
    if (msg) {
      return {
        field: field ?? 'form',
        text: msg.endsWith('.') ? msg : `${msg}.`,
      };
    }
  }
  return null;
}

/** Where a refusal belongs: under the field it names, else below the fields (after Sends to). */
export function placeRefusal(error: unknown): ServerError {
  const schema = schemaRefusal(error);
  if (schema) {
    return schema;
  }
  const text = refusalText(error) ?? 'Could not save. Try again.';
  const code = refusalCode(error);
  const words = text.toLowerCase();
  if (code === 'slo_name_taken' || code === 'monitor_name_in_use') {
    return { field: 'name', text };
  }
  if (code === 'invalid_slo') {
    if (words.includes('filter') || words.includes('rollup') || words.includes('set by the slo')) {
      return { field: 'filter', text };
    }
    if (words.includes('target')) {
      return { field: 'target', text };
    }
    if (words.includes('latency') || words.includes(' ms')) {
      return { field: 'latencyMs', text };
    }
    if (words.includes('window') || words.includes('days')) {
      return { field: 'windowDays', text };
    }
    if (words.includes('service')) {
      return { field: 'service', text };
    }
    if (words.includes('group')) {
      return { field: 'groupIds', text };
    }
    if (words.includes('name')) {
      return { field: 'name', text };
    }
  }
  return { field: 'form', text };
}

/** "Would have fired 2 times, first Dec 3 14:00 UTC", or once with how long, or not at all. */
export function firedWords(firings: readonly SloPreviewFiring[], now: number): string {
  if (!firings.length) {
    return 'Would not have fired';
  }
  const first = Date.parse(firings[0].startedAt);
  const when = `${utcClock(first, now)} UTC`;
  if (firings.length > 1) {
    return `Would have fired ${firings.length} times, first ${when}`;
  }
  const end = firings[0].endedAt ? Date.parse(firings[0].endedAt) : null;
  return end === null
    ? `Would have fired once: ${when}, still firing`
    : `Would have fired once: ${when}, for ${durationWords(end - first)}`;
}

/** What this save does to the budget, said before it is saved. */
export function changeEffects(
  draft: SloDraft,
  saved: SloDraft,
  slo: SloDetail
): Array<{ label: string; text: string }> {
  // Alerts firing now, not the checks that could not decide, which the SLO read lists too.
  const open = slo.firings.filter(isFiringNow).length;
  const openText = open ? `${open} ${open === 1 ? 'firing' : 'firings'}` : 'No firing';
  const target = Number(draft.target);
  const { budget } = slo;
  if (countingChanged(draft, saved) || draft.windowDays !== saved.windowDays) {
    return [
      { label: 'Budget left', text: `Counted again over ${draft.windowDays} days once saved` },
      { label: 'Open now', text: openText },
    ];
  }
  if (!Number.isFinite(target) || target <= 0 || target >= 100 || !budget.total || budget.error) {
    return [{ label: 'Open now', text: openText }];
  }
  const allowWas = 1 - slo.targetPercent / 100;
  const allowNow = 1 - target / 100;
  const bad = budget.bad ?? 0;
  const leftNow = 100 * (1 - bad / (allowNow * budget.total));
  const was = budgetView(budget);
  const now = budgetView({
    ...budget,
    budgetLeftPercent: leftNow,
    allowedBad: allowNow * budget.total,
  });
  const leftText = (view: ReturnType<typeof budgetView>) =>
    view.over ? `0%, ${view.over}` : view.left;
  const burnNow =
    budget.burn1h === null || budget.burn1h === undefined
      ? null
      : (budget.burn1h * allowWas) / allowNow;
  return [
    {
      label: 'Budget left',
      text:
        leftText(now) === leftText(was) ? leftText(now) : `${leftText(now)}, was ${leftText(was)}`,
    },
    {
      label: 'Burning at',
      text:
        burnText(burnNow) === burnText(budget.burn1h)
          ? burnText(burnNow)
          : `${burnText(burnNow)}, was ${burnText(budget.burn1h)}`,
    },
    { label: 'Open now', text: openText },
  ];
}
