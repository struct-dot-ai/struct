import type { ReactNode } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import {
  alertStateOf,
  budgetView,
  burnText,
  countText,
  objectiveSentence,
  percentText,
  sloStateOf,
  type AlertHealth,
} from './slo-view';
import { SloChart } from './SloChart';
import { focusRing, outlinedButton } from '../redesign/classes';
import { PageHeader } from '../redesign/PageHeader';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { HOUR } from '../redesign/timeWords';
import { sloRoutes } from './routes';
import { useSlos } from './source';
import { cn } from '../cn';
import { firingRowState } from '../monitors/firings/firings-view';
import { KindPill } from '../monitors/monitors-tab/KindPill';
import { useCanConfigureMonitors } from './source';
import { SeverityWord } from '../monitors/shared/SeverityMark';
import { StateWord } from '../monitors/shared/StateWord';
import { durationWords, utcClock } from '../monitors/shared/time';
import { isNotFound, useSloDetail } from './slo-data';
import { useSloAlertHealth } from './slo-data';
import {
  firedSpans,
  isAlertRow,
  lastFiredText,
  sloExploreHref,
  sloStats,
  type Stat,
} from './slo-page';
import { SloMenu } from './SloMenu';
import { useSloActions } from './useSloActions';
import type { SloDetail } from '../dashboards/models';

const box = 'border-edge rounded-[8px] border';
const sectionTitle = 'text-ink m-0 text-[13px] font-medium';
const ALERT_NAMES = { fast: 'Fast burn', slow: 'Slow burn' } as const;
const NO_DATA_WORDS = {
  alert: 'alert',
  resolve: 'close the firing',
  ignore: 'keep the state',
} as const;

function Stats({ stats }: { stats: Stat[] }) {
  return (
    <dl className="m-0 grid grid-cols-2 gap-x-6 gap-y-4 md:grid-cols-4">
      {stats.map((stat) => (
        <div key={stat.label} className="flex min-w-0 flex-col gap-1">
          <dt className="text-ink-mid text-[11px]">{stat.label}</dt>
          <dd className="m-0 flex min-w-0 items-baseline gap-1">
            <span
              className={cn(
                'truncate text-[22px] font-medium tabular-nums leading-none',
                stat.status ? 'text-status-strong' : 'text-ink'
              )}
            >
              {stat.value}
            </span>
            {stat.unit ? <span className="text-ink-mid text-[12px]">{stat.unit}</span> : null}
          </dd>
          {stat.note ? (
            <dd className="text-ink-mid m-0 truncate text-[11px]">{stat.note}</dd>
          ) : null}
        </div>
      ))}
    </dl>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div role="group" aria-label={label} className="flex min-w-0 flex-col gap-1">
      <span className="text-ink-mid text-[11px]">{label}</span>
      <span className="text-ink min-w-0 text-[12px]">{children}</span>
    </div>
  );
}

function Legend({ items }: { items: Array<{ key: string; mark: ReactNode; text: string }> }) {
  return (
    <span className="text-ink-mid flex flex-wrap items-center gap-3 text-[11px]">
      {items.map((item) => (
        <span key={item.key} className="inline-flex items-center gap-1.5">
          {item.mark}
          {item.text}
        </span>
      ))}
    </span>
  );
}

const lineMark = (className: string) => (
  <span aria-hidden="true" className={cn('inline-block h-0 w-3.5 border-t-[1.5px]', className)} />
);
const shadeMark = (
  <span aria-hidden="true" className="bg-status-tint inline-block size-[9px] rounded-[2px]" />
);

function SloBody({ slo, healthOf }: { slo: SloDetail; healthOf: AlertHealth }) {
  const now = Date.now();
  const { budget } = slo;
  const view = budgetView(budget);
  const asOf = Date.parse(budget.asOf);
  const windowStart = Date.parse(budget.windowStart);
  const spans = firedSpans(slo.firings, now);
  // Alert rows only (`alert_row_clause`): the SLO read returns its alerts' every row, and those
  // that did not fire (missing data, failed checks, Can't run episodes) are on each alert's page.
  const alertRows = slo.firings.filter(isAlertRow);
  const notAlerts = slo.firings.length - alertRows.length;
  const inWindow = spans.filter((span) => span.to >= windowStart);
  const lastSixHours = asOf - 6 * HOUR;
  const nothingCounted = !budget.error && budget.total === 0;
  const fastLine = slo.alerts.find((alert) => alert.kind === 'fast')?.burnRate ?? 14.4;
  const slowLine = slo.alerts.find((alert) => alert.kind === 'slow')?.burnRate ?? 6;
  return (
    <div className="flex flex-col gap-7">
      {budget.error ? (
        <div role="alert" className={cn(box, 'text-ink px-4 py-3 text-[12px]')}>
          Could not read the budget: {budget.error}
        </div>
      ) : null}
      <Stats stats={sloStats(slo, now)} />
      {nothingCounted ? (
        <section className={cn(box, 'flex flex-col gap-2 px-4 py-3.5 text-[12px]')}>
          <h2 className={sectionTitle}>Nothing counted in the last {slo.windowDays} days</h2>
          <p className="text-ink-sec m-0">
            It counts requests to <span className="text-ink font-medium">{slo.service}</span> where{' '}
            <span className="text-ink font-mono text-[11px]">{slo.filter || 'every request'}</span>.
            Until requests arrive, no burn rate can be worked out; alerting on missing data follows
            the setting below.
          </p>
          <div className="flex flex-wrap items-center gap-3">
            <Link to={sloExploreHref(slo)} className={cn(outlinedButton, 'h-7')}>
              Open in Explore
            </Link>
            {slo.noDataBehavior ? (
              <span className="text-ink-mid text-[11px]">
                If data stops: {NO_DATA_WORDS[slo.noDataBehavior]}
                {slo.noDataBehavior === 'alert' && slo.noDataThresholdSeconds
                  ? ` after ${durationWords(slo.noDataThresholdSeconds * 1000)}`
                  : ''}
              </span>
            ) : null}
          </div>
        </section>
      ) : null}
      {/* A budget the server could not read comes with no series: no chart stands in for it. */}
      {budget.error ? null : (
        <div className="grid min-w-0 gap-7 lg:grid-cols-2">
          <section className="flex min-w-0 flex-col gap-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 className={sectionTitle}>Budget left</h2>
              {inWindow.length ? (
                <Legend items={[{ key: 'fired', mark: shadeMark, text: 'a burn alert fired' }]} />
              ) : null}
            </div>
            <SloChart
              label={`Error budget left over the last ${slo.windowDays} days.${
                view.known ? ` It stands at ${view.left}.` : ' Nothing was counted.'
              }${inWindow.length ? ' Times a burn alert fired are shaded.' : ''}`}
              from={windowStart}
              to={asOf}
              series={[
                {
                  name: 'Budget left',
                  tone: 'ink',
                  points: slo.budgetSeries.map((point) => ({
                    at: Date.parse(point.at),
                    value: point.budgetLeftPercent ?? null,
                  })),
                },
              ]}
              shades={inWindow}
              unit="%"
              top={100}
              axis="days"
            />
          </section>
          <section className="flex min-w-0 flex-col gap-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 className={sectionTitle}>Burn rate, last 6 hours</h2>
              <Legend
                items={[
                  { key: '1h', mark: lineMark('border-ink-sec'), text: 'over 1 hour' },
                  { key: '6h', mark: lineMark('border-ink-muted'), text: 'over 6 hours' },
                  {
                    key: 'lines',
                    mark: lineMark('border-ink-muted border-dashed'),
                    text: 'the alert lines',
                  },
                ]}
              />
            </div>
            <SloChart
              label={`Burn rate over the last 6 hours, over 1 hour and over 6 hours, against the alert lines at ${fastLine} and ${slowLine}.${
                budget.burn1h === null || budget.burn1h === undefined
                  ? ' Nothing was counted in the last hour.'
                  : ` Over 1 hour it is ${burnText(budget.burn1h)} now.`
              }`}
              from={lastSixHours}
              to={asOf}
              series={[
                {
                  name: 'over 1 hour',
                  tone: 'ink',
                  points: slo.burnSeries.map((point) => ({
                    at: Date.parse(point.at),
                    value: point.burn1h ?? null,
                  })),
                },
                {
                  name: 'over 6 hours',
                  tone: 'soft',
                  points: slo.burnSeries.map((point) => ({
                    at: Date.parse(point.at),
                    value: point.burn6h ?? null,
                  })),
                },
              ]}
              lines={[
                { value: fastLine, label: `${fastLine}×` },
                { value: slowLine, label: `${slowLine}×` },
              ]}
              shades={spans.filter((span) => span.to >= lastSixHours)}
              unit="×"
              axis="hours"
            />
          </section>
        </div>
      )}
      <section className="flex min-w-0 flex-col gap-2.5">
        <div className="flex items-baseline gap-2">
          <h2 className={sectionTitle}>What used the budget</h2>
          <span className="text-ink-mid text-[11px]">last {slo.windowDays} days</span>
        </div>
        <div className={cn(box, 'overflow-hidden')}>
          {slo.usedBy.length ? (
            <table
              aria-label="What used the budget"
              className="w-full table-fixed border-collapse text-[12px]"
            >
              <thead>
                <tr className="text-ink-mid text-left text-[11px]">
                  <th scope="col" className="py-[9px] pl-4 pr-3 font-normal">
                    What
                  </th>
                  <th scope="col" className="w-[90px] px-2 py-[9px] text-right font-normal">
                    Failed
                  </th>
                  <th scope="col" className="w-[120px] py-[9px] pl-2 pr-4 font-normal sm:w-[200px]">
                    Share of the budget
                  </th>
                </tr>
              </thead>
              <tbody>
                {slo.usedBy.map((used) => {
                  const share = used.budgetPercent ?? null;
                  return (
                    <tr key={used.route || '(none)'} className="border-hair border-t">
                      <td
                        className="text-ink truncate py-[11px] pl-4 pr-3 font-mono text-[11px]"
                        title={used.route}
                      >
                        {used.route || <span className="text-ink-mid font-sans">No route</span>}
                      </td>
                      <td className="text-ink px-2 py-[11px] text-right tabular-nums">
                        {countText(used.bad)}
                      </td>
                      <td className="py-[11px] pl-2 pr-4">
                        <span className="flex items-center gap-2">
                          <span
                            aria-hidden="true"
                            className="bg-track relative hidden h-1 w-16 shrink-0 rounded-full sm:inline-block"
                          >
                            <span
                              className="bg-bar absolute inset-y-0 left-0 rounded-full"
                              style={{ width: `${Math.max(0, Math.min(100, share ?? 0))}%` }}
                            />
                          </span>
                          <span className="text-ink tabular-nums">
                            {share === null ? '–' : `${Math.round(share).toLocaleString('en-US')}%`}
                          </span>
                        </span>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          ) : (
            <p className="text-ink-mid m-0 px-4 py-3 text-[12px]">
              {/* The breakdown is read apart from the budget: empty with failures counted, it failed. */}
              {budget.error || (budget.bad ?? 0) > 0
                ? 'Could not read what used the budget.'
                : 'Nothing failed in this window.'}
            </p>
          )}
          {view.known ? (
            <p className="border-hair text-ink-mid m-0 border-t px-4 py-2.5 text-[11px]">
              {countText(budget.bad ?? 0)} failed of {countText(budget.total ?? 0)} requests.{' '}
              {view.out
                ? `The budget was ${countText(budget.allowedBad ?? 0)}.`
                : `${countText(Math.max(0, (budget.allowedBad ?? 0) - (budget.bad ?? 0)))} more may fail in this window.`}
            </p>
          ) : null}
        </div>
      </section>
      <section className="flex min-w-0 flex-col gap-2.5">
        <h2 className={sectionTitle}>Burn alerts</h2>
        <div className={cn(box, 'overflow-hidden')}>
          <table
            aria-label="Burn alerts"
            className="w-full table-fixed border-collapse text-[12px]"
          >
            <thead>
              <tr className="text-ink-mid text-left text-[11px]">
                <th scope="col" className="w-[96px] py-[9px] pl-4 pr-2 font-normal">
                  Alert
                </th>
                <th scope="col" className="px-2 py-[9px] font-normal">
                  Fires when
                </th>
                <th
                  scope="col"
                  className="hidden w-[110px] px-2 py-[9px] font-normal md:table-cell"
                >
                  Severity
                </th>
                <th
                  scope="col"
                  className="hidden w-[150px] px-2 py-[9px] font-normal lg:table-cell"
                >
                  Sends to
                </th>
                <th scope="col" className="w-[110px] px-2 py-[9px] font-normal sm:w-[150px]">
                  State
                </th>
                <th
                  scope="col"
                  className="hidden w-[190px] py-[9px] pl-2 pr-4 font-normal md:table-cell"
                >
                  Last fired
                </th>
              </tr>
            </thead>
            <tbody>
              {slo.alerts.map((alert) => (
                <tr key={alert.kind} className="border-hair border-t">
                  <td className="py-[11px] pl-4 pr-2 align-baseline">
                    {alert.monitorId ? (
                      <Link
                        to={sloRoutes.monitor(alert.monitorId)}
                        className={cn(
                          'text-ink rounded-[4px] font-medium hover:underline',
                          focusRing
                        )}
                      >
                        {ALERT_NAMES[alert.kind]}
                      </Link>
                    ) : (
                      <span className="text-ink font-medium">{ALERT_NAMES[alert.kind]}</span>
                    )}
                  </td>
                  <td className="text-ink-sec px-2 py-[11px] align-baseline">
                    {percentText(alert.budgetPercent)}% of the budget goes in{' '}
                    {alert.longWindowSeconds === 3600
                      ? '1 hour'
                      : `${alert.longWindowSeconds / 3600} hours`}{' '}
                    ({alert.burnRate}×)
                  </td>
                  <td className="hidden px-2 py-[11px] align-baseline md:table-cell">
                    <SeverityWord severity={alert.severity} />
                  </td>
                  <td className="text-ink-sec hidden truncate px-2 py-[11px] align-baseline lg:table-cell">
                    <SendsToGroups ids={slo.notificationGroupIds ?? []} />
                  </td>
                  <td className="px-2 py-[11px] align-baseline">
                    <StateWord state={slo.enabled ? alertStateOf(alert, now, healthOf) : 'off'} />
                  </td>
                  <td className="text-ink-mid hidden py-[11px] pl-2 pr-4 align-baseline text-[11px] tabular-nums md:table-cell">
                    {lastFiredText(alert, slo.firings, now)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>
      <section className="flex min-w-0 flex-col gap-2.5">
        <div className="flex items-baseline gap-2">
          <h2 className={sectionTitle}>Firings</h2>
          <span className="text-ink-mid text-[11px]">last 30 days</span>
        </div>
        <div className={cn(box, 'overflow-hidden')}>
          {alertRows.length ? (
            <table aria-label="Firings" className="w-full table-fixed border-collapse text-[12px]">
              <thead>
                <tr className="text-ink-mid text-left text-[11px]">
                  <th scope="col" className="w-[150px] py-[9px] pl-4 pr-2 font-normal">
                    Started
                  </th>
                  <th scope="col" className="px-2 py-[9px] font-normal">
                    Alert
                  </th>
                  <th scope="col" className="w-[120px] px-2 py-[9px] font-normal">
                    State
                  </th>
                  <th
                    scope="col"
                    className="hidden w-[110px] py-[9px] pl-2 pr-4 font-normal sm:table-cell"
                  >
                    Lasted
                  </th>
                </tr>
              </thead>
              <tbody>
                {alertRows.slice(0, 20).map((firing) => {
                  const alert = slo.alerts.find((one) => one.monitorId === firing.monitorId);
                  // As the Firings tab words it: an open firing about missing data says No data.
                  const word = firingRowState(firing);
                  const started = Date.parse(firing.startedAt);
                  const ended = firing.endedAt ? Date.parse(firing.endedAt) : null;
                  return (
                    <tr key={firing.id} className="border-hair border-t">
                      <td className="py-[11px] pl-4 pr-2 align-baseline tabular-nums">
                        <Link
                          to={`${sloRoutes.monitor(firing.monitorId)}?firing=${encodeURIComponent(firing.id)}`}
                          className={cn('text-ink rounded-[4px] hover:underline', focusRing)}
                        >
                          {utcClock(started, now)} UTC
                        </Link>
                      </td>
                      <td className="text-ink-sec truncate px-2 py-[11px] align-baseline">
                        {alert ? ALERT_NAMES[alert.kind] : firing.monitorName}
                      </td>
                      <td className="px-2 py-[11px] align-baseline">
                        <StateWord state={word.look} word={word.word} />
                      </td>
                      <td className="text-ink-mid hidden py-[11px] pl-2 pr-4 align-baseline text-[11px] tabular-nums sm:table-cell">
                        {ended === null
                          ? `${durationWords(now - started)} so far`
                          : durationWords(ended - started)}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          ) : (
            <p className="text-ink-mid m-0 px-4 py-3 text-[12px]">No firing in the last 30 days.</p>
          )}
        </div>
        {notAlerts ? (
          <p className="text-ink-mid m-0 text-[11px]">
            Not listed: {notAlerts} {notAlerts === 1 ? 'row' : 'rows'} that did not fire, such as
            missing data, a failed check or Can’t run. Each burn alert’s page shows them.
          </p>
        ) : null}
      </section>
    </div>
  );
}

/**
 * One SLO's page (`/monitors/slos/:sloId`): its state, severity, objective
 * and groups; the budget left, the burn, when its budget runs out; the budget over the window and
 * the burn of the last 6 hours against both alert lines; what used the budget; its two burn
 * alerts; and their firings, each opening on its monitor's page.
 */
export function SloPage() {
  const { sloId = '' } = useParams();
  const navigate = useNavigate();
  const detail = useSloDetail(sloId);
  const healthOf = useSloAlertHealth();
  const canConfigure = useCanConfigureMonitors();
  const actions = useSloActions({
    onDeleted: () => void navigate(sloRoutes.list()),
  });
  const back = { label: 'Monitors', to: sloRoutes.list() };
  // A 404 wins over an earlier answer: the SLO was deleted, here or elsewhere, and its actions
  // must not show again.
  const gone = isNotFound(detail.error);
  const slo = gone ? undefined : detail.data;

  if (!slo) {
    let body;
    if (detail.isPending) {
      body = <LoadingState rows={6} label="Loading SLO" />;
    } else if (gone) {
      body = <EmptyState title="This SLO is not there any more" />;
    } else {
      body = (
        <ErrorState
          error={detail.error}
          title="Could not load this SLO"
          onRetry={() => void detail.refetch()}
          retrying={detail.isFetching}
        />
      );
    }
    return (
      <div className="flex w-full flex-col">
        <PageHeader title="SLO" back={back} />
        {body}
      </div>
    );
  }

  const now = Date.now();
  const { state, note } = sloStateOf(slo, now, healthOf);
  const fast = slo.alerts.find((alert) => alert.kind === 'fast');
  return (
    <div className="flex w-full flex-col">
      <PageHeader
        title={slo.name}
        back={back}
        mark={<KindPill>SLO</KindPill>}
        actions={
          <>
            {canConfigure ? (
              <Link to={sloRoutes.edit(slo.id)} className={outlinedButton}>
                Edit
              </Link>
            ) : null}
            <SloMenu
              slo={slo}
              state={state}
              canConfigure={canConfigure}
              actions={actions}
              variant="control"
            />
          </>
        }
      />
      {detail.isError ? (
        <div
          role="alert"
          className={cn(
            box,
            'text-ink mb-4 flex flex-wrap items-center gap-3 px-4 py-2.5 text-[12px]'
          )}
        >
          <span className="min-w-0">Could not refresh this SLO. This is from the last read.</span>
          <button
            type="button"
            onClick={() => void detail.refetch()}
            disabled={detail.isFetching}
            className={cn(outlinedButton, 'h-6 px-2.5')}
          >
            Try again
          </button>
        </div>
      ) : null}
      <div className="mb-7 grid grid-cols-2 gap-x-6 gap-y-3 md:flex md:flex-wrap md:gap-x-10">
        <Fact label="State">
          <StateWord state={state} note={note} />
        </Fact>
        {fast ? (
          <Fact label="Severity">
            <SeverityWord severity={fast.severity} />
          </Fact>
        ) : null}
        <Fact label="Objective">
          <span className="text-ink break-words">{objectiveSentence(slo)}</span>
        </Fact>
        <Fact label="Sends to">
          <SendsToGroups ids={slo.notificationGroupIds ?? []} />
        </Fact>
        <Fact label="Explore">
          <Link
            to={sloExploreHref(slo)}
            className={cn('text-ink rounded-[4px] underline-offset-2 hover:underline', focusRing)}
          >
            Open in Explore
          </Link>
        </Fact>
      </div>
      <SloBody slo={slo} healthOf={healthOf} />
      {actions.dialog}
    </div>
  );
}

/**
 * Where the alerts send, as the form's Sends to says it: "Loading groups" until the groups are
 * read, "Could not load groups" with Try again when they can't be, and a group that is gone by
 * name, never left out. A key that may not read groups sees how many.
 */
function SendsToGroups({ ids }: { ids: readonly string[] }) {
  const groups = useSlos().useNotificationGroups();
  if (!ids.length) {
    return <span className="text-ink-sec">No group</span>;
  }
  if (groups.isPending) {
    return <span className="text-ink-mid">Loading groups</span>;
  }
  if (groups.isError) {
    return (
      <span role="alert" className="text-ink inline-flex flex-wrap items-center gap-2">
        Could not load groups
        <button
          type="button"
          onClick={() => void groups.refetch()}
          disabled={groups.isFetching}
          className={cn(
            'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 underline underline-offset-2 disabled:opacity-50',
            focusRing
          )}
        >
          Try again
        </button>
      </span>
    );
  }
  if (!groups.data) {
    return (
      <span className="text-ink-sec">{ids.length === 1 ? '1 group' : `${ids.length} groups`}</span>
    );
  }
  const names = ids.map(
    (id) => groups.data?.find((group) => group.id === id)?.name ?? 'A group that no longer exists'
  );
  return <span className="text-ink-sec">{names.join(', ')}</span>;
}
