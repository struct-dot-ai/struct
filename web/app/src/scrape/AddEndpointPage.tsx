import { useId, useRef, useState, type ReactNode } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import { toast } from 'sonner';
import { cn } from 'struct-web-ui';
import { ChoiceMenu } from 'struct-web-ui/monitors/form';
import { focusRing, outlinedButton } from 'struct-web-ui/redesign/classes';
import { InfoMark } from 'struct-web-ui/redesign/InfoMark';
import { PageHeader } from 'struct-web-ui/redesign/PageHeader';
import { ErrorState, LoadingState } from 'struct-web-ui/redesign/states';
import { ApiError, describeApiError } from '../api';
import { useScrapePresets, useScrapeWrites } from './reads';
import {
  authOf,
  endpointErrors,
  NEW_ENDPOINT,
  requestOf,
  testSummary,
  type AuthType,
  type EndpointForm,
  type ScrapePreset,
  type ScrapeTestResult,
} from './scrape-facts';
import { SCRAPE_HREF } from './ScrapeEndpointsPage';

const fieldClass = `h-8 min-w-0 rounded-[6px] border border-edge bg-transparent px-2.5 text-[16px] text-ink outline-none transition-colors hover:border-edge-strong disabled:opacity-60 aria-[invalid=true]:border-status md:text-[12px] ${focusRing}`;
const smallButton = `inline-flex h-6 shrink-0 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;
const ghostButton = `inline-flex h-8 shrink-0 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-transparent bg-transparent px-3 text-[11px] text-ink-mid transition-colors hover:text-ink disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;
const AUTH_CHOICES = [
  { value: 'none', label: 'None' },
  { value: 'basic', label: 'Basic' },
  { value: 'bearer', label: 'Bearer token' },
] as const;

type TestState =
  | { status: 'running' }
  | { status: 'done'; result: ScrapeTestResult }
  | { status: 'error'; message: string };

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div
      role="group"
      aria-label={label}
      className="border-hair grid grid-cols-1 gap-2 border-t py-2.5 sm:grid-cols-[120px_minmax(0,1fr)] sm:items-center sm:gap-4"
    >
      <span aria-hidden="true" className="text-ink-mid text-[12px]">
        {label}
      </span>
      <div className="flex min-w-0 flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

function FieldError({ id, text }: { id?: string; text: string | undefined }) {
  return text ? (
    <span id={id} className="text-status basis-full text-[11px]">
      {text}
    </span>
  ) : null;
}

function refusal(error: unknown, fallback: string) {
  if (error instanceof ApiError && (error.status === 400 || error.status === 409)) {
    return error.message;
  }
  return describeApiError(error) ?? fallback;
}

function Editor({ presets }: { presets: readonly ScrapePreset[] }) {
  const navigate = useNavigate();
  const writes = useScrapeWrites();
  const ids = useId();
  const [form, setForm] = useState<EndpointForm>(NEW_ENDPOINT);
  const [tried, setTried] = useState(false);
  const [test, setTest] = useState<TestState | null>(null);
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const seq = useRef(0);
  const preset = presets.find((each) => each.key === form.preset);
  const auth = authOf(form, preset);
  const errors = endpointErrors(form, preset, tried);
  const blocked = Object.values(endpointErrors(form, preset, true)).some(Boolean);

  const update = (patch: Partial<EndpointForm>) => {
    seq.current += 1;
    setForm((current) => ({ ...current, ...patch }));
    setTest(null);
    setProblem(null);
  };

  const runTest = async (): Promise<ScrapeTestResult | null> => {
    setTried(true);
    if (blocked) return null;
    seq.current += 1;
    const mine = seq.current;
    setTest({ status: 'running' });
    try {
      const result = await writes.test(requestOf(form, preset));
      if (mine === seq.current) setTest({ status: 'done', result });
      return result;
    } catch (error) {
      if (mine === seq.current) {
        setTest({ status: 'error', message: refusal(error, 'Struct could not scrape it.') });
      }
      return null;
    }
  };

  const add = async () => {
    if (saving) return;
    setSaving(true);
    setProblem(null);
    try {
      const tested = test?.status === 'done' && test.result.ok ? test.result : await runTest();
      if (!tested?.ok) return;
      const added = await writes.add({ ...requestOf(form, preset), enabled: true });
      toast.success(`Added ${added.name}.`);
      void navigate(SCRAPE_HREF);
    } catch (error) {
      setProblem(`Could not add the endpoint: ${refusal(error, 'try again')}`);
    } finally {
      setSaving(false);
    }
  };

  const result = test?.status === 'done' ? test.result : null;
  return (
    <div className="flex w-full flex-col pb-12">
      <PageHeader
        title="Add endpoint"
        back={{ label: 'Scrape endpoints', to: SCRAPE_HREF }}
        actions={
          <div className="flex flex-wrap items-center justify-end gap-2">
            <Link to={SCRAPE_HREF} className={ghostButton}>
              Cancel
            </Link>
            <button
              type="button"
              onClick={() => void add()}
              disabled={saving || test?.status === 'running'}
              aria-busy={saving || undefined}
              className={outlinedButton}
            >
              {saving ? 'Adding…' : 'Add endpoint'}
            </button>
          </div>
        }
      />
      {problem ? (
        <p role="alert" className="text-status m-0 pt-3 text-[12px]">
          {problem}
        </p>
      ) : null}
      <div className="flex flex-wrap items-start gap-x-12 gap-y-7 pt-[22px]">
        <fieldset
          disabled={saving}
          aria-label="The endpoint"
          className="border-hair m-0 min-w-0 flex-[999_1_460px] border-0 border-b p-0 text-[12px]"
        >
          <Row label="Service">
            <ChoiceMenu
              label="Preset"
              value={form.preset}
              choices={presets.map((each) => ({ value: each.key, label: each.label }))}
              onChange={(key) => update({ preset: key, parameters: {}, url: '', username: '' })}
              disabled={saving}
            />
            {preset ? <InfoMark label="What this preset needs">{preset.secret}</InfoMark> : null}
            {preset?.docs ? (
              <a
                href={preset.docs}
                target="_blank"
                rel="noreferrer"
                className="text-ink-mid text-[11px] underline"
              >
                Its docs
              </a>
            ) : null}
          </Row>
          {preset?.url ? (
            <Row label="URL">
              <span className="text-ink-sec min-w-0 break-all font-mono text-[11px]">
                {preset.url}
              </span>
            </Row>
          ) : (
            <Row label="URL">
              <input
                type="text"
                inputMode="url"
                aria-label="URL"
                spellCheck={false}
                autoComplete="off"
                placeholder="https://example.com/metrics"
                value={form.url}
                onChange={(event) => update({ url: event.target.value })}
                aria-invalid={errors.url ? true : undefined}
                aria-describedby={errors.url ? `${ids}-url` : undefined}
                className={cn(fieldClass, 'flex-[1_1_260px] font-mono')}
              />
              <FieldError id={`${ids}-url`} text={errors.url} />
            </Row>
          )}
          {(preset?.parameters ?? []).map((parameter) => (
            <Row key={parameter} label={parameter}>
              <input
                type="text"
                aria-label={parameter}
                spellCheck={false}
                autoComplete="off"
                value={form.parameters[parameter] ?? ''}
                onChange={(event) =>
                  update({ parameters: { ...form.parameters, [parameter]: event.target.value } })
                }
                aria-invalid={errors[`parameter:${parameter}`] ? true : undefined}
                className={cn(fieldClass, 'flex-[1_1_220px] font-mono')}
              />
              <FieldError text={errors[`parameter:${parameter}`]} />
            </Row>
          ))}
          <Row label="Sign-in">
            {preset?.auth ? (
              <span className="text-ink-sec">
                {preset.auth === 'basic' ? 'Basic' : 'Bearer token'}
              </span>
            ) : (
              <ChoiceMenu
                label="Sign-in"
                value={form.authType}
                choices={AUTH_CHOICES}
                onChange={(authType: AuthType) => update({ authType })}
                disabled={saving}
              />
            )}
            {auth === 'basic' ? (
              preset?.username ? (
                <span className="text-ink-mid">as {preset.username}</span>
              ) : (
                <input
                  type="text"
                  aria-label="Username"
                  placeholder="Username"
                  spellCheck={false}
                  autoComplete="off"
                  value={form.username}
                  onChange={(event) => update({ username: event.target.value })}
                  aria-invalid={errors.username ? true : undefined}
                  className={cn(fieldClass, 'flex-[1_1_140px]')}
                />
              )
            ) : null}
            {auth !== 'none' ? (
              <input
                type="password"
                aria-label={auth === 'basic' ? 'Password' : 'Token'}
                placeholder={auth === 'basic' ? 'Password' : 'Token'}
                autoComplete="new-password"
                value={form.secret}
                onChange={(event) => update({ secret: event.target.value })}
                aria-invalid={errors.secret ? true : undefined}
                className={cn(fieldClass, 'flex-[1_1_180px]')}
              />
            ) : null}
            {auth !== 'none' ? (
              <InfoMark label="About the sign-in">
                It is stored encrypted and never shown again.
              </InfoMark>
            ) : null}
            <FieldError text={errors.username ?? errors.secret} />
          </Row>
          <Row label="Name">
            <input
              type="text"
              aria-label="Name"
              spellCheck={false}
              autoComplete="off"
              placeholder={preset?.key === 'generic' ? 'checkout-api' : 'From the preset'}
              value={form.name}
              onChange={(event) => update({ name: event.target.value })}
              aria-invalid={errors.name ? true : undefined}
              aria-describedby={errors.name ? `${ids}-name` : undefined}
              className={cn(fieldClass, 'flex-[1_1_240px] font-mono')}
            />
            <span className="text-ink-mid text-[11px]">The service name of its metrics</span>
            <FieldError id={`${ids}-name`} text={errors.name} />
          </Row>
        </fieldset>
        <section
          aria-label="Test scrape"
          className="min-w-0 max-w-[460px] flex-[1_1_360px] text-[12px]"
        >
          <div className="flex items-center justify-between gap-3 pb-3">
            <span className="text-ink-sec font-medium">Test scrape</span>
            <button
              type="button"
              onClick={() => void runTest()}
              disabled={test?.status === 'running' || saving}
              aria-busy={test?.status === 'running' || undefined}
              className={smallButton}
            >
              {result ? 'Test again' : 'Test'}
            </button>
          </div>
          <p className="text-ink-mid m-0 pb-2.5">
            One scrape that stores nothing. An endpoint is added only once a scrape succeeds.
          </p>
          {test?.status === 'running' ? (
            <p aria-live="polite" className="text-agent m-0 pb-2.5">
              Scraping…
            </p>
          ) : null}
          {test?.status === 'error' ? (
            <p role="alert" className="text-status m-0 pb-2.5">
              Could not scrape it: {test.message}
            </p>
          ) : null}
          {result ? (
            <div aria-live="polite">
              <div className="flex items-baseline gap-[7px] pb-2.5">
                <span
                  aria-hidden="true"
                  className={cn(
                    'size-[7px] flex-none self-center rounded-full',
                    result.ok ? 'bg-dot' : 'bg-status'
                  )}
                />
                <span className={cn('font-semibold', result.ok ? 'text-ink' : 'text-status')}>
                  {result.ok ? 'Scraped' : 'Failed'}
                </span>
                <span className="text-ink-sec min-w-0">{testSummary(result)}</span>
              </div>
              <dl className="m-0 grid grid-cols-[96px_minmax(0,1fr)] gap-x-3 gap-y-1.5">
                <dt className="text-ink-mid">Service</dt>
                <dd className="m-0 font-mono">{result.name}</dd>
                <dt className="text-ink-mid">URL</dt>
                <dd className="m-0 break-all font-mono">{result.url}</dd>
                {result.notAlertable.length > 0 ? (
                  <>
                    <dt className="text-ink-mid">Summaries</dt>
                    <dd className="m-0">
                      {`${result.notAlertable.length} stored without quantiles a monitor can use`}
                    </dd>
                  </>
                ) : null}
              </dl>
              {result.metrics.length > 0 ? (
                <table
                  aria-label="Metrics found"
                  className="mt-4 w-full table-fixed border-collapse text-[11px]"
                >
                  <thead>
                    <tr className="text-ink-mid text-left">
                      <th scope="col" className="py-1 pr-2 font-normal">
                        Metric
                      </th>
                      <th scope="col" className="w-[80px] px-2 py-1 font-normal">
                        Type
                      </th>
                      <th scope="col" className="w-[64px] py-1 pl-2 text-right font-normal">
                        Series
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {result.metrics.slice(0, 12).map((metric) => (
                      <tr key={metric.name} className="border-hair border-t">
                        <td className="truncate py-1 pr-2 font-mono" title={metric.name}>
                          {metric.name}
                        </td>
                        <td className="text-ink-sec px-2 py-1">{metric.type}</td>
                        <td className="py-1 pl-2 text-right tabular-nums">{metric.samples}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              ) : null}
              {result.metricCount > 12 ? (
                <p className="text-ink-mid m-0 pt-1.5 text-[11px]">
                  {`and ${(result.metricCount - 12).toLocaleString('en-US')} more`}
                </p>
              ) : null}
            </div>
          ) : null}
        </section>
      </div>
    </div>
  );
}

/** Adding one scrape endpoint: its preset and what it asks for, a test scrape, then the add. */
export function AddEndpointPage() {
  const presets = useScrapePresets();
  if (presets.isPending) {
    return (
      <div className="flex w-full flex-col pb-12">
        <PageHeader title="Add endpoint" back={{ label: 'Scrape endpoints', to: SCRAPE_HREF }} />
        <LoadingState size="pane" label="Loading the presets" />
      </div>
    );
  }
  if (presets.isError) {
    return (
      <div className="flex w-full flex-col pb-12">
        <PageHeader title="Add endpoint" back={{ label: 'Scrape endpoints', to: SCRAPE_HREF }} />
        <ErrorState
          error={presets.error}
          size="pane"
          title="Could not load the presets"
          detail={describeApiError(presets.error)}
          onRetry={() => void presets.refetch()}
          retrying={presets.isFetching}
        />
      </div>
    );
  }
  return <Editor presets={presets.data} />;
}
