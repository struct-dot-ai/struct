import { useId, useRef, useState, type ReactNode } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import { cn } from '../../cn';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { ConfirmDialog } from '../../redesign/ConfirmDialog';
import { InfoMark } from '../../redesign/InfoMark';
import { PageHeader } from '../../redesign/PageHeader';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { type LeaveTarget, useLeaveGuard } from '../../redesign/useLeaveGuard';
import { ChoiceMenu } from '../form/FormControls';
import { SEVERITY_WORDS } from '../shared/severity';
import { utcClock } from '../shared/time';
import { failedOutcome, trackCheckEvent } from './check-events';
import { everyText, failureText, msText, openFiringsOf } from './check-facts';
import {
  canRun,
  changedFields,
  checkErrors,
  createRequest,
  definitionChanged,
  formOfCheck,
  headerKey,
  INTERVALS,
  markedCount,
  MAX_GROUPS,
  MAX_HEADERS,
  MAX_STATUSES,
  METHODS,
  NEW_CHECK,
  problemOf,
  SEVERITIES,
  STATUS_CHOICES,
  testRequest,
  TIMEOUTS,
  updateRequest,
  type CheckErrors,
  type CheckForm,
  type FieldKey,
  type Problem,
} from './check-form';
import { AddMenu, Chip } from './Chips';
import { useSynthetics } from './source';
import { useRefreshChecks } from './useCheckActions';
import type { Monitor } from '../models';
import type { SyntheticMonitor, SyntheticMonitorRunResult } from './models';

const fieldClass = `h-8 min-w-0 rounded-[6px] border border-edge bg-transparent px-2.5 text-[16px] text-ink outline-none transition-colors hover:border-edge-strong disabled:opacity-60 aria-[invalid=true]:border-status md:text-[12px] ${focusRing}`;
const smallButton = `inline-flex h-6 shrink-0 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;
const ghostButton = `inline-flex h-8 shrink-0 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-transparent bg-transparent px-3 text-[11px] text-ink-mid transition-colors hover:text-ink disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;

type TestState =
  | { status: 'running' }
  | { status: 'done'; result: SyntheticMonitorRunResult }
  | { status: 'error'; message: string };

function Row({
  label,
  quiet = false,
  children,
}: {
  label: string;
  /** A follow-on row of the same field: its label is read, not shown. */
  quiet?: boolean;
  children: ReactNode;
}) {
  return (
    <div
      role="group"
      aria-label={label}
      className="border-hair grid grid-cols-1 gap-2 border-t py-2.5 sm:grid-cols-[120px_minmax(0,1fr)] sm:items-center sm:gap-4"
    >
      <span
        aria-hidden="true"
        className={cn('text-ink-mid text-[12px]', quiet && 'hidden sm:block')}
      >
        {quiet ? '' : label}
      </span>
      <div className="flex min-w-0 flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

function Was({ text }: { text: string | undefined }) {
  return text ? (
    <span className="text-ink-mid min-w-0 truncate whitespace-nowrap text-[11px]" title={text}>
      was {text}
    </span>
  ) : null;
}

function FieldError({ id, text }: { id?: string; text: string | undefined }) {
  return text ? (
    <span id={id} className="text-status basis-full text-[11px]">
      {text}
    </span>
  ) : null;
}

function resultRows(
  result: SyntheticMonitorRunResult,
  form: CheckForm,
  editing: boolean,
  locations: readonly string[]
): Array<[string, string]> {
  const took = msText(result.durationSeconds * 1000);
  const maxMs = form.maxMs.trim();
  const rows: Array<[string, string]> = [
    ['Status', result.statusCode ? String(result.statusCode) : 'No answer'],
    [
      'Took',
      result.passed && maxMs
        ? `${took}, of ${Number(maxMs).toLocaleString('en-US')} ms allowed`
        : took,
    ],
    ['Tries', result.attempts >= 2 ? `${result.attempts}, the second 2 s after the first` : '1'],
  ];
  if (form.method === 'GET' && form.text) {
    if (result.passed) {
      rows.push(['Body', 'Contains the text']);
    } else if ((result.error ?? '').includes('does not contain')) {
      rows.push(['Body', 'Does not contain the text']);
    }
  }
  let certificate = 'None: the URL is not HTTPS';
  if (typeof result.tlsDaysRemaining === 'number') {
    certificate = `${Math.floor(result.tlsDaysRemaining).toLocaleString('en-US')} days left`;
  } else if (/^https:/i.test(form.url.trim())) {
    certificate = 'Not read';
  }
  rows.push(['Certificate', certificate]);
  if (locations.length > 0) {
    rows.push(['From', locations.join(', ')]);
  }
  if (!editing && !result.passed && form.alert) {
    rows.push([
      'If created',
      `It would alert after its second failed run, about ${(2 * form.intervalSeconds) / 60} minutes in`,
    ]);
  }
  return rows;
}

/**
 * The form for one check, new or stored: the request, its headers, its
 * schedule, what a pass is, its alert and name at the left; a test run at the right. A field that
 * changed says what it was; leaving with changes asks first.
 */
function CheckEditor({
  check,
  rule,
  checks,
  limit,
  openFiringCount,
  groupsById,
  readOnly,
}: {
  check: SyntheticMonitor | undefined;
  rule: Monitor | undefined;
  /** The workspace's checks, when known: names must differ. */
  checks: readonly SyntheticMonitor[] | undefined;
  /** The workspace's limit, when a new check would pass it. */
  limit: number | undefined;
  /** The alert rule's open firings, when known. */
  openFiringCount: number | undefined;
  groupsById: ReadonlyMap<string, { name: string }>;
  readOnly: boolean;
}) {
  const navigate = useNavigate();
  const refresh = useRefreshChecks();
  const {
    create,
    update: save,
    test: testRun,
    run,
    failure,
    track,
    toast,
    hrefs,
    publicUrlsOnly,
  } = useSynthetics();
  const listHref = hrefs.list;
  const ids = useId();
  const editing = check !== undefined;
  const [initial] = useState<CheckForm>(() => (check ? formOfCheck(check, rule) : NEW_CHECK));
  const [form, setForm] = useState<CheckForm>(initial);
  const [tried, setTried] = useState(false);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [problem, setProblem] = useState<Problem | null>(null);
  const [test, setTest] = useState<TestState | null>(null);
  const testSeq = useRef(0);
  const [leaving, setLeaving] = useState<LeaveTarget | null>(null);

  const groupName = (id: string) => groupsById.get(id)?.name ?? 'Unknown group';
  const otherNames = (checks ?? [])
    .filter((item) => item.id !== check?.id)
    .map((item) => item.name);
  const errors: CheckErrors = checkErrors(form, {
    tried,
    otherNames,
    limit,
    publicOnly: publicUrlsOnly,
  });
  // The server's one refusal shows on its field until the form changes.
  const shown = { ...errors, headers: [...errors.headers] };
  if (problem?.field === 'headers' && problem.header !== undefined) {
    shown.headers[problem.header] ??= problem.message;
  } else if (problem?.field && problem.field !== 'headers') {
    shown[problem.field] ??= problem.message;
  }
  // A test needs no name (it runs as "Test") and sends to nobody, so those are not counted here.
  const marked = markedCount({ ...errors, name: undefined, groups: undefined });
  const changes = changedFields(initial, form, groupName);
  const was = (key: FieldKey) =>
    editing ? changes.find((change) => change.key === key)?.was : undefined;
  const dirty = changes.length > 0;
  // Leaving with changes asks first: Cancel, the page's Back, a link in the app, the browser's
  // Back, and closing the window. Discarding goes where the person was going.
  const leaveFor = useLeaveGuard(dirty && !readOnly, setLeaving);

  const update = (patch: Partial<CheckForm>) => {
    testSeq.current += 1;
    setForm((current) => ({ ...current, ...patch }));
    // A change makes the last test stale, so it goes.
    setTest(null);
    setProblem(null);
  };

  const leave = () => void navigate(listHref);
  const requestLeave = () => (dirty && !readOnly ? setLeaving({ to: listHref }) : leave());

  const submit = async () => {
    if (savingRef.current || readOnly) {
      return;
    }
    const final = checkErrors(form, {
      tried: true,
      otherNames,
      limit,
      publicOnly: publicUrlsOnly,
    });
    if (markedCount(final) > 0 || final.count || !form.name.trim() || !form.url.trim()) {
      setTried(true);
      return;
    }
    savingRef.current = true;
    setSaving(true);
    setProblem(null);
    let saved = false;
    try {
      if (check) {
        const body = updateRequest(initial, form);
        if (Object.keys(body).length > 0) {
          await save(check.id, body);
          toast.success(`Saved ${form.name.trim()}.`);
        }
      } else {
        await create(createRequest(form));
        toast.success(`Created ${form.name.trim()}.`);
      }
      saved = true;
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties: { action: check ? 'update' : 'create', outcome: 'done' },
      });
    } catch (error) {
      const failed = failure(error);
      const status = failed.status;
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties:
          check && status === 404
            ? { action: 'update', outcome: 'gone' }
            : { action: check ? 'update' : 'create', ...failedOutcome(status) },
      });
      setProblem(
        problemOf(
          failed,
          form,
          editing ? 'Could not save the check.' : 'Could not create the check.'
        )
      );
    } finally {
      savingRef.current = false;
      setSaving(false);
      // The rule as it was: a changed severity shows on its page, and a deleted one is gone.
      void refresh([check?.alertMonitorId]);
    }
    if (saved) {
      leave();
    }
  };

  // Run as stored runs what is stored now, which a later read may show another session changed:
  // then Run tests what is shown here instead, so its result is about the settings beside it.
  const changedElsewhere =
    check !== undefined && definitionChanged(initial, formOfCheck(check, rule));
  const runStored = editing && !definitionChanged(initial, form) && !changedElsewhere;
  const testBody = runStored ? null : testRequest(form);
  const runTest = async () => {
    if (test?.status === 'running' || readOnly) {
      return;
    }
    if (!canRun(form, checkErrors(form, { tried: true, otherNames, publicOnly: publicUrlsOnly }))) {
      setTried(true);
      return;
    }
    if (!runStored && !testBody) {
      return;
    }
    testSeq.current += 1;
    const seq = testSeq.current;
    setTest({ status: 'running' });
    try {
      const data =
        runStored && check ? await run(check.id) : await testRun(testBody ?? createRequest(form));
      if (seq === testSeq.current) {
        setTest({ status: 'done', result: data });
      }
      trackCheckEvent(track, {
        name: 'synthetics.check_run_outcome',
        properties: {
          kind: runStored ? 'stored' : 'test',
          outcome: data.passed ? 'passed' : 'failed',
        },
      });
    } catch (error) {
      trackCheckEvent(track, {
        name: 'synthetics.check_run_outcome',
        properties: { kind: runStored ? 'stored' : 'test', outcome: 'error' },
      });
      if (seq === testSeq.current) {
        const found = problemOf(failure(error), form, 'Struct could not run it.');
        setTest({ status: 'error', message: found.message });
        if (found.field) {
          setProblem(found);
        }
      }
    }
  };

  const result = test?.status === 'done' ? test.result : null;
  let lastTest: string | null = null;
  if (result) {
    lastTest = result.passed ? 'Last test passed' : 'Last test failed';
  }
  const saveLabel = editing ? 'Save changes' : 'Create check';
  const runWord = editing ? 'Run' : 'Test';
  const runLabel = result ? `${runWord} again` : runWord;
  const knownGroups = [...groupsById.entries()].filter(([id]) => !form.groupIds.includes(id));
  const statusLeft = STATUS_CHOICES.filter((status) => !form.statuses.includes(status));
  const timeouts = TIMEOUTS.some((value) => value === form.timeoutSeconds)
    ? TIMEOUTS
    : [...TIMEOUTS, form.timeoutSeconds].sort((a, b) => a - b);
  const storedHeaders = form.headers.some((row) => row.stored !== null);

  const header = (
    <PageHeader
      title={editing ? 'Edit check' : 'New check'}
      back={{ label: 'Synthetics', onClick: requestLeave }}
      mark={
        readOnly ? (
          <InfoMark label="About this check">
            Changing checks needs the permission to change monitors.
          </InfoMark>
        ) : undefined
      }
      actions={
        readOnly ? undefined : (
          <div className="flex flex-wrap items-center justify-end gap-2">
            {lastTest ? (
              <span
                className={cn(
                  'whitespace-nowrap text-[11px]',
                  result?.passed ? 'text-ink-mid' : 'text-status'
                )}
              >
                {lastTest}
              </span>
            ) : null}
            <button type="button" onClick={requestLeave} className={ghostButton}>
              Cancel
            </button>
            <button
              type="button"
              onClick={() => void submit()}
              disabled={saving}
              aria-busy={saving || undefined}
              className={outlinedButton}
            >
              {saving ? 'Saving…' : saveLabel}
            </button>
          </div>
        )
      }
    />
  );

  return (
    <div className="flex w-full flex-col pb-12">
      {header}
      {problem && !problem.field ? (
        <p role="alert" className="text-status m-0 pt-3 text-[12px]">
          {problem.message}
        </p>
      ) : null}
      <div className="flex flex-wrap items-start gap-x-12 gap-y-7 pt-[22px]">
        <fieldset
          disabled={saving || readOnly}
          aria-label="The check"
          className="border-hair m-0 min-w-0 flex-[999_1_460px] border-0 border-b p-0 text-[12px]"
        >
          <Row label="Request">
            <ChoiceMenu
              label="Method"
              value={form.method}
              choices={METHODS.map((value) => ({ value, label: value }))}
              onChange={(method) => update({ method })}
              disabled={saving || readOnly}
            />
            <input
              type="text"
              inputMode="url"
              aria-label="URL"
              spellCheck={false}
              autoComplete="off"
              value={form.url}
              onChange={(event) => update({ url: event.target.value })}
              aria-invalid={shown.url ? true : undefined}
              aria-describedby={shown.url ? `${ids}-url` : undefined}
              className={cn(fieldClass, 'flex-[1_1_260px] font-mono')}
            />
            <Was text={was('request')} />
            <FieldError id={`${ids}-url`} text={shown.url} />
          </Row>
          <Row label="Headers">
            {form.headers.map((row, index) => (
              <span key={row.key} className="flex min-w-0 basis-full flex-wrap items-center gap-2">
                <input
                  type="text"
                  aria-label={`Header ${index + 1} name`}
                  spellCheck={false}
                  autoComplete="off"
                  value={row.name}
                  onChange={(event) =>
                    update({
                      headers: form.headers.map((item) =>
                        item.key === row.key ? { ...item, name: event.target.value } : item
                      ),
                    })
                  }
                  aria-invalid={shown.headers[index] ? true : undefined}
                  className={cn(fieldClass, 'flex-[1_1_140px] font-mono')}
                />
                <input
                  type="text"
                  aria-label={`Header ${index + 1} value`}
                  spellCheck={false}
                  autoComplete="off"
                  placeholder={row.stored !== null && !row.typed ? '••••••••••••' : undefined}
                  value={row.value}
                  onChange={(event) =>
                    update({
                      headers: form.headers.map((item) =>
                        item.key === row.key
                          ? { ...item, value: event.target.value, typed: true }
                          : item
                      ),
                    })
                  }
                  className={cn(fieldClass, 'flex-[2_1_180px] font-mono')}
                />
                <button
                  type="button"
                  aria-label={`Remove header ${row.name.trim() || index + 1}`}
                  title="Remove"
                  onClick={() =>
                    update({ headers: form.headers.filter((item) => item.key !== row.key) })
                  }
                  className={smallButton}
                >
                  Remove
                </button>
                <FieldError text={shown.headers[index]} />
              </span>
            ))}
            {form.headers.length < MAX_HEADERS ? (
              <button
                type="button"
                onClick={() =>
                  update({
                    headers: [
                      ...form.headers,
                      { key: headerKey(), name: '', value: '', stored: null, typed: true },
                    ],
                  })
                }
                className={smallButton}
              >
                Add header
              </button>
            ) : (
              <span className="text-ink-mid text-[11px]">
                20 headers, the most a check can send
              </span>
            )}
            <InfoMark label="About header values">
              {`Values are stored encrypted and are not shown again.${storedHeaders ? ' Type over a stored value to replace it.' : ''}`}
            </InfoMark>
            <Was text={was('headers')} />
          </Row>
          <Row label="Runs">
            <span className="text-ink-mid">every</span>
            <ChoiceMenu
              label="Runs every"
              value={String(form.intervalSeconds)}
              choices={INTERVALS.map((value) => ({
                value: String(value),
                label: everyText(value),
              }))}
              onChange={(value) =>
                update({ intervalSeconds: INTERVALS.find((each) => String(each) === value) ?? 60 })
              }
              disabled={saving || readOnly}
            />
            <Was text={was('every')} />
            <span className="text-ink-mid">each try may take</span>
            <ChoiceMenu
              label="Each try may take"
              value={String(form.timeoutSeconds)}
              choices={timeouts.map((value) => ({ value: String(value), label: `${value} s` }))}
              onChange={(value) => update({ timeoutSeconds: Number(value) })}
              disabled={saving || readOnly}
            />
            <Was text={was('timeout')} />
          </Row>
          <Row label="Passes when">
            <span className="text-ink-mid">the status is</span>
            {form.statuses.map((status) => (
              <Chip
                key={status}
                label={status}
                removeLabel={`Remove the status ${status}`}
                disabled={saving || readOnly}
                onRemove={() =>
                  update({ statuses: form.statuses.filter((item) => item !== status) })
                }
              />
            ))}
            {form.statuses.length < MAX_STATUSES && statusLeft.length > 0 ? (
              <AddMenu
                label="Add status"
                options={statusLeft.map((value) => ({ value, label: value }))}
                onAdd={(status) => update({ statuses: [...form.statuses, status] })}
                disabled={saving || readOnly}
              />
            ) : null}
            <Was text={was('statuses')} />
            <FieldError text={shown.statuses} />
          </Row>
          <Row label="Answers within" quiet>
            <span className="text-ink-mid">it answers within</span>
            <input
              type="text"
              inputMode="numeric"
              aria-label="Longest duration in milliseconds"
              value={form.maxMs}
              onChange={(event) => update({ maxMs: event.target.value })}
              aria-invalid={shown.maxMs ? true : undefined}
              aria-describedby={shown.maxMs ? `${ids}-max` : undefined}
              className={cn(fieldClass, 'w-24 tabular-nums')}
            />
            <span className="text-ink-mid">ms</span>
            <Was text={was('maxMs')} />
            <FieldError id={`${ids}-max`} text={shown.maxMs} />
          </Row>
          <Row label="Body contains" quiet>
            <span className="text-ink-mid">the body contains</span>
            <input
              type="text"
              aria-label="Text the body must contain"
              value={form.text}
              onChange={(event) => update({ text: event.target.value })}
              aria-invalid={shown.text ? true : undefined}
              aria-describedby={shown.text ? `${ids}-text` : undefined}
              className={cn(fieldClass, 'flex-[1_1_200px]')}
            />
            <Was text={was('text')} />
            <FieldError id={`${ids}-text`} text={shown.text} />
          </Row>
          <Row label="Alerts">
            <button
              type="button"
              aria-pressed={form.alert}
              aria-label="Alerts"
              onClick={() => update({ alert: !form.alert })}
              className={cn(smallButton, 'h-8 px-3', form.alert && 'bg-fill-selected font-medium')}
            >
              {form.alert ? 'On' : 'Off'}
            </button>
            {form.alert ? (
              <>
                <span className="text-ink-mid">after 2 failed runs in a row, as</span>
                <ChoiceMenu
                  label="Severity"
                  value={form.severity}
                  choices={SEVERITIES.map((value) => ({ value, label: SEVERITY_WORDS[value] }))}
                  onChange={(severity) => update({ severity })}
                  disabled={saving || readOnly}
                />
              </>
            ) : (
              <span className="text-ink-mid">it runs and tells nobody</span>
            )}
            <Was text={was('alert')} />
          </Row>
          {form.alert ? (
            <Row label="Sends to">
              {form.groupIds.map((id) => (
                <Chip
                  key={id}
                  label={groupName(id)}
                  removeLabel={`Remove ${groupName(id)}`}
                  disabled={saving || readOnly}
                  onRemove={() => update({ groupIds: form.groupIds.filter((item) => item !== id) })}
                />
              ))}
              {form.groupIds.length === 0 ? (
                <span className="text-ink-mid">No group, so nobody is told</span>
              ) : null}
              {knownGroups.length > 0 && form.groupIds.length < MAX_GROUPS ? (
                <AddMenu
                  label="Add group"
                  options={knownGroups.map(([id, group]) => ({ value: id, label: group.name }))}
                  onAdd={(id) => update({ groupIds: [...form.groupIds, id] })}
                  disabled={saving || readOnly}
                />
              ) : null}
              <Was text={was('groups')} />
              <FieldError text={shown.groups} />
            </Row>
          ) : null}
          <Row label="Name">
            <input
              type="text"
              aria-label="Name"
              autoComplete="off"
              value={form.name}
              onChange={(event) => update({ name: event.target.value })}
              aria-invalid={shown.name ? true : undefined}
              aria-describedby={shown.name ? `${ids}-name` : undefined}
              className={cn(fieldClass, 'flex-[1_1_240px]')}
            />
            <Was text={was('name')} />
            <FieldError id={`${ids}-name`} text={shown.name} />
          </Row>
        </fieldset>
        {readOnly ? null : (
          <section
            aria-label={editing ? 'Run with these changes' : 'Test run'}
            className="min-w-0 max-w-[460px] flex-[1_1_360px] text-[12px]"
          >
            <div className="flex items-center justify-between gap-3 pb-3">
              <span className="text-ink-sec font-medium">
                {editing ? 'Run with these changes' : 'Test run'}
              </span>
              <button
                type="button"
                onClick={() => void runTest()}
                disabled={test?.status === 'running' || saving || (!runStored && !testBody)}
                aria-busy={test?.status === 'running' || undefined}
                className={smallButton}
              >
                {runLabel}
              </button>
            </div>
            {marked > 0 ? (
              <p className="text-status m-0 pb-2.5">
                {marked === 1
                  ? 'Fix the marked field to test this check.'
                  : `Fix the ${marked} marked fields to test this check.`}
              </p>
            ) : null}
            {changedElsewhere ? (
              <p className="text-ink-mid m-0 pb-2.5">
                The check was changed elsewhere since this page opened: Run tests what is shown
                here.
              </p>
            ) : null}
            {!runStored && !testBody && marked === 0 ? (
              <p className="text-ink-mid m-0 pb-2.5">
                {definitionChanged(initial, form)
                  ? 'Type the stored header values to run with these changes.'
                  : 'Type the stored header values to test what is shown here.'}
              </p>
            ) : null}
            {shown.count ? <p className="text-status m-0 pb-2.5">{shown.count}</p> : null}
            {test?.status === 'running' ? (
              <p aria-live="polite" className="text-agent m-0 pb-2.5">
                Running…
              </p>
            ) : null}
            {test?.status === 'error' ? (
              <p role="alert" className="text-status m-0 pb-2.5">
                Could not run it: {test.message}
              </p>
            ) : null}
            {result ? (
              <div aria-live="polite">
                <div className="flex items-baseline gap-[7px] pb-2.5">
                  <span
                    aria-hidden="true"
                    className={cn(
                      'size-[7px] flex-none self-center rounded-full',
                      result.passed ? 'bg-dot' : 'bg-status'
                    )}
                  />
                  <span className={cn('font-semibold', result.passed ? 'text-ink' : 'text-status')}>
                    {result.passed ? 'Passed' : 'Failed'}
                  </span>
                  <span className="text-ink-sec min-w-0">{failureText(result)}</span>
                </div>
                <dl className="m-0 grid grid-cols-[96px_minmax(0,1fr)] gap-x-3 gap-y-1.5">
                  {resultRows(result, form, editing, check?.locations ?? []).map(
                    ([label, value]) => (
                      <div key={label} className="contents">
                        <dt className="text-ink-mid">{label}</dt>
                        <dd className="m-0 tabular-nums">{value}</dd>
                      </div>
                    )
                  )}
                </dl>
              </div>
            ) : null}
            {editing && openFiringCount !== undefined && openFiringCount > 0 && check ? (
              <dl className="m-0 grid grid-cols-[96px_minmax(0,1fr)] gap-x-3 gap-y-1.5 pt-4">
                <dt className="text-ink-mid">Open now</dt>
                <dd className="m-0">
                  {openFiringCount === 1 ? '1 firing' : `${openFiringCount} firings`}
                  {check.consecutiveFailures > 0
                    ? `: failed ${check.consecutiveFailures} ${check.consecutiveFailures === 1 ? 'run' : 'runs'} in a row`
                    : ''}
                </dd>
                <dt className="text-ink-mid">After saving</dt>
                <dd className="m-0">
                  {afterSaving(
                    form,
                    check,
                    form.intervalSeconds !== initial.intervalSeconds,
                    Date.now()
                  )}
                </dd>
              </dl>
            ) : null}
          </section>
        )}
      </div>
      <ConfirmDialog
        open={leaving !== null}
        onOpenChange={(open) => {
          if (!open) {
            setLeaving(null);
          }
        }}
        title={editing ? 'Leave without saving?' : 'Leave without creating?'}
        subject={editing ? check?.name : undefined}
        facts={
          editing
            ? changes.map((change) => ({
                label: change.label,
                value: `${change.was} to ${change.now}`,
              }))
            : undefined
        }
        cancelLabel="Keep editing"
        confirmLabel={editing ? 'Discard changes' : 'Discard'}
        onConfirm={() => {
          const target = leaving;
          setLeaving(null);
          if (target) {
            leaveFor(target);
          }
        }}
      />
    </div>
  );
}

/**
 * What saving does to the alert's open firing: switching the alert off deletes its rule, which
 * closes the firing and sends the all-clear at once; otherwise it stays open until a run passes,
 * and a check that is off has no run coming. The next run is the one already scheduled: a save
 * that changes the interval keeps it (the server keeps `nextRunAt`), and the new interval counts
 * from it. A check with no run scheduled is due a minute after its last change (`stoppedSince`).
 */
function afterSaving(
  form: CheckForm,
  check: SyntheticMonitor,
  intervalChanged: boolean,
  now: number
): string {
  if (!form.alert) {
    return 'Its alert rule is deleted: the firing closes and the all-clear goes out now.';
  }
  if (!check.enabled) {
    return 'It stays open. The check is off, so no run is due to close it.';
  }
  const next = Date.parse(check.nextRunAt ?? '');
  let when = 'due within a minute';
  if (Number.isFinite(next)) {
    when = next > now ? `due at ${utcClock(next, now)} UTC` : 'due now';
  }
  return intervalChanged
    ? `It stays open until a run passes. The next run is still ${when}; the new interval starts after it.`
    : `It stays open until a run passes. The next run is ${when}.`;
}

function Frame({ title, children }: { title: string; children: ReactNode }) {
  const { hrefs } = useSynthetics();
  return (
    <div className="flex w-full flex-col pb-12">
      <PageHeader title={title} back={{ label: 'Synthetics', to: hrefs.list }} />
      <div className="pt-[22px]">{children}</div>
    </div>
  );
}

/**
 * The page for one synthetic check, new or stored: a check has no page to read, only this form,
 * reached from the Synthetics tab and returning to it. A person who may not change checks sees
 * the settings read-only.
 */
export function SyntheticCheckPage() {
  const { checkId } = useParams<{ checkId?: string }>();
  const editing = checkId !== undefined;
  const { useChecks, useCheck, useRule, canConfigure, failure, hrefs, monitors } = useSynthetics();
  const { useGroups, useOpenFirings } = monitors;
  const list = useChecks();
  const groupsById = useGroups();
  const openFirings = useOpenFirings();
  const errorStatus = (error: unknown) => failure(error).status;
  // Read afresh on every open: the form starts once from what it reads, so it must never start
  // from settings a save (here or elsewhere) has since replaced.
  const read = useCheck(checkId ?? '', editing);
  // Its alert rule too, whose groups start the form: a save sends the groups whole, so a copy
  // cached before another session changed them would put back what it replaced.
  const ruleId = read.data?.alertMonitorId ?? undefined;
  const ruleRead = useRule(ruleId);
  const checks = list.data?.monitors;
  const max = list.data?.maxMonitors;
  // The form starts when the check and its rule are read afresh (a rule that is gone counts as
  // none); a copy kept after a failed read never starts it. Once started it stays: a later read,
  // failed or not, never resets what is being typed.
  const fresh = read.isSuccess && read.isFetchedAfterMount ? read.data : undefined;
  const ruleAnswered = ruleRead.isFetchedAfterMount && !ruleRead.isFetching;
  const ruleFresh = ruleAnswered && ruleRead.isSuccess ? ruleRead.data : undefined;
  const ruleGone = ruleAnswered && ruleRead.isError && errorStatus(ruleRead.error) === 404;
  const readyNow =
    fresh !== undefined &&
    (!fresh.alertMonitorId || ruleFresh?.id === fresh.alertMonitorId || ruleGone);
  const [startedFor, setStartedFor] = useState<string | null>(null);
  if (readyNow && checkId !== undefined && startedFor !== checkId) {
    setStartedFor(checkId);
  }
  const started = readyNow || (startedFor === checkId && read.data !== undefined);

  if (!editing) {
    const atLimit = checks !== undefined && max !== undefined && checks.length >= max;
    return (
      <CheckEditor
        key="new"
        check={undefined}
        rule={undefined}
        checks={checks}
        limit={atLimit ? max : undefined}
        openFiringCount={undefined}
        groupsById={groupsById}
        readOnly={!canConfigure}
      />
    );
  }
  if (!started && (read.isPending || !read.isFetchedAfterMount)) {
    return (
      <Frame title="Edit check">
        <LoadingState size="pane" label="Loading the check" />
      </Frame>
    );
  }
  if (!started && read.isError) {
    return (
      <Frame title="Edit check">
        {errorStatus(read.error) === 404 ? (
          <EmptyState
            size="pane"
            title="This check is not there any more"
            action={
              <Link to={hrefs.list} className={outlinedButton}>
                Synthetics
              </Link>
            }
          />
        ) : (
          <ErrorState
            error={read.error}
            size="pane"
            title="Could not load the check"
            onRetry={() => void read.refetch()}
            retrying={read.isFetching}
          />
        )}
      </Frame>
    );
  }
  const check = read.data;
  if (!started || !check) {
    return (
      <Frame title="Edit check">
        {ruleRead.isError && errorStatus(ruleRead.error) !== 404 ? (
          <ErrorState
            error={ruleRead.error}
            size="pane"
            title="Could not load the check’s alert"
            onRetry={() => void ruleRead.refetch()}
            retrying={ruleRead.isFetching}
          />
        ) : (
          <LoadingState size="pane" label="Loading the check" />
        )}
      </Frame>
    );
  }
  // The latest good read of its rule: the form took its groups once, on starting, and a later
  // read changes nothing that is being typed.
  const rule = ruleFresh?.id === check.alertMonitorId ? ruleFresh : undefined;
  // A failed refresh keeps the last read, which may miss a firing opened since: unknown.
  const open = openFirings.isError
    ? undefined
    : openFiringsOf(openFirings.data, check.alertMonitorId);
  return (
    <CheckEditor
      key={check.id}
      check={check}
      rule={rule}
      checks={checks}
      limit={undefined}
      openFiringCount={open?.length}
      groupsById={groupsById}
      readOnly={!canConfigure}
    />
  );
}
