import { useMemo } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router-dom';
import { cn } from '../../cn';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { MoreMenu, MoreMenuItem } from '../../redesign/MoreMenu';
import { PageHeader } from '../../redesign/PageHeader';
import { SearchField } from '../../redesign/SearchField';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { SendsTo } from '../shared/SendsTo';
import { StateWord } from '../shared/StateWord';
import { type TabLoadOutcome, useReportTabLoad } from './check-events';
import {
  checkStateOf,
  everyText,
  lastRunNote,
  lastRunText,
  matchesSearch,
  openFiringsOf,
  ranNowText,
  requestText,
  sortChecks,
  type CheckState,
} from './check-facts';
import { RUN_SLOTS, type RunSlot } from './check-runs';
import { CheckAskDialog } from './CheckAskDialog';
import { RunStrip } from './RunStrip';
import { useSynthetics } from './source';
import { useCheckActions, type CheckActions, type RanNow } from './useCheckActions';
import type { MonitorsTabProps } from '../MonitorsPage';
import type { Monitor } from '../models';
import type { SyntheticMonitor } from './models';

const boxClass = 'border-edge overflow-hidden rounded-[8px] border';
const NO_RUNS: readonly RunSlot[] = Array<RunSlot>(RUN_SLOTS).fill('none');
const smallButton = `inline-flex h-6 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;

type Row = { check: SyntheticMonitor; state: CheckState; rule: Monitor | undefined };

/** The line Run now leaves under its row: orange while it runs, red when it failed. */
function RanNowLine({ ran, now, onRetry }: { ran: RanNow; now: number; onRetry: () => void }) {
  if (ran.status === 'running') {
    return <span className="text-agent">Running now…</span>;
  }
  if (ran.status === 'error') {
    return (
      <span className="text-status flex flex-wrap items-center gap-2">
        Could not run it: {ran.message}
        <button type="button" onClick={onRetry} className={smallButton}>
          Try again
        </button>
      </span>
    );
  }
  return (
    <span className={ran.result.passed ? 'text-ink-mid' : 'text-status'}>
      {ranNowText(ran.result, ran.at, now)}
    </span>
  );
}

function CheckMenu({ check, actions }: { check: SyntheticMonitor; actions: CheckActions }) {
  const navigate = useNavigate();
  const { hrefs } = useSynthetics();
  const running = actions.ranNow[check.id]?.status === 'running';
  return (
    <MoreMenu variant="row" label={`More for ${check.name}`}>
      <MoreMenuItem disabled={running} onSelect={() => void actions.runNow(check)}>
        Run now
      </MoreMenuItem>
      <MoreMenuItem onSelect={() => void navigate(hrefs.edit(check.id))}>Edit</MoreMenuItem>
      <MoreMenuItem
        disabled={actions.pending}
        onSelect={() => (check.enabled ? actions.turnOff(check) : void actions.turnOn(check))}
      >
        {check.enabled ? 'Turn off' : 'Turn on'}
      </MoreMenuItem>
      <MoreMenuItem destructive onSelect={() => actions.remove(check)}>
        Delete
      </MoreMenuItem>
    </MoreMenu>
  );
}

/**
 * The Synthetics tab: every synthetic check with its request, interval,
 * last run, state, last 24 hours and where it sends, searched by name or URL. People who may
 * change monitors get New check and each row's menu: Run now, Edit, Turn off or on, Delete.
 */
export function SyntheticsTab({ tabs }: MonitorsTabProps) {
  const [params, setParams] = useSearchParams();
  const q = params.get('q') ?? '';
  const { useChecks, useRuns, canConfigure, hrefs, monitors: reads } = useSynthetics();
  const { useMonitorList, useOpenFirings, useGroups } = reads;
  const list = useChecks();
  const monitors = useMonitorList();
  const groupsById = useGroups();
  const openFirings = useOpenFirings();
  const actions = useCheckActions();
  const checks = list.data?.monitors;
  const runs = useRuns((checks?.length ?? 0) > 0);
  const now = Date.now();
  let runsOutcome: TabLoadOutcome | undefined;
  if (runs.isError) {
    runsOutcome = 'unavailable';
  } else if (runs.data) {
    runsOutcome = runs.data.byCheck.size > 0 ? 'complete' : 'no_runs';
  }
  let checksOutcome: TabLoadOutcome | undefined;
  if (!list.isPending) {
    checksOutcome = list.data ? 'complete' : 'unavailable';
  }
  useReportTabLoad('checks', checksOutcome);
  useReportTabLoad('runs', runsOutcome);

  const rulesById = useMemo(
    () => new Map((monitors.data ?? []).map((monitor) => [monitor.id, monitor])),
    [monitors.data]
  );
  const rows: Row[] = sortChecks(
    (checks ?? []).map((check) => {
      const rule = check.alertMonitorId ? rulesById.get(check.alertMonitorId) : undefined;
      return {
        check,
        rule,
        state: checkStateOf(check, rule, now),
      };
    })
  );
  const shown = rows.filter((row) => matchesSearch(row.check, q));

  const setQuery = (next: string) =>
    setParams(
      (current) => {
        const out = new URLSearchParams(current);
        if (next) {
          out.set('q', next);
        } else {
          out.delete('q');
        }
        return out;
      },
      { replace: true }
    );

  const newCheck = canConfigure ? (
    <Link to={hrefs.new} className={outlinedButton}>
      New check
    </Link>
  ) : null;
  const controls = (
    <>
      <SearchField label="Search checks" value={q} onChange={setQuery} />
      {newCheck}
    </>
  );

  const sendsTo = (row: Row) => {
    if (!row.check.alertMonitorId) {
      return <span className="text-ink-mid">No alert</span>;
    }
    if (row.rule) {
      return <SendsTo monitor={row.rule} groupsById={groupsById} />;
    }
    // The rule is not known yet, or the list failed: never say "No group" for it.
    return (
      <span className="text-ink-mid" title="Not known">
        —
      </span>
    );
  };

  let body;
  if (list.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={4} label="Loading checks" />
      </section>
    );
  } else if (list.isError) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={list.error}
          size="pane"
          title="Could not load checks"
          onRetry={() => void list.refetch()}
          retrying={list.isFetching}
        />
      </section>
    );
  } else if (rows.length === 0) {
    body = (
      <section className={boxClass}>
        <EmptyState size="pane" title="No checks" action={newCheck} />
      </section>
    );
  } else if (shown.length === 0) {
    body = (
      <div
        className={cn(boxClass, 'text-ink-mid flex items-center gap-3 px-4 py-[18px] text-[12px]')}
      >
        No checks match
        <button type="button" onClick={() => setQuery('')} className={smallButton}>
          Clear search
        </button>
      </div>
    );
  } else {
    body = (
      <section aria-label="Synthetic checks">
        {runs.isError ? (
          <div
            role="alert"
            className="text-ink-mid mb-2.5 flex flex-wrap items-center gap-2 text-[11px]"
          >
            {runs.data
              ? 'Could not refresh the last 24 hours of runs, so they are not shown.'
              : 'Could not read the last 24 hours of runs.'}
            <button
              type="button"
              onClick={() => void runs.refetch()}
              disabled={runs.isFetching}
              className={smallButton}
            >
              Try again
            </button>
          </div>
        ) : null}
        <div className={boxClass}>
          <table aria-label="Checks" className="w-full table-fixed border-collapse text-[12px]">
            <thead>
              <tr className="text-ink-mid text-left text-[11px]">
                <th scope="col" className="py-[9px] pl-4 pr-2 font-normal">
                  Name
                </th>
                <th scope="col" className="hidden px-2 py-[9px] font-normal xl:table-cell">
                  Request
                </th>
                <th scope="col" className="hidden w-[64px] px-2 py-[9px] font-normal xl:table-cell">
                  Every
                </th>
                <th
                  scope="col"
                  className="hidden w-[150px] px-2 py-[9px] font-normal lg:table-cell"
                >
                  Last run
                </th>
                <th scope="col" className="w-[128px] px-2 py-[9px] font-normal sm:w-[180px]">
                  State
                </th>
                <th
                  scope="col"
                  className="hidden w-[150px] px-2 py-[9px] font-normal md:table-cell lg:w-[180px]"
                >
                  Last 24 hours
                </th>
                <th
                  scope="col"
                  className="hidden w-[130px] px-2 py-[9px] font-normal lg:table-cell"
                >
                  Sends to
                </th>
                <th scope="col" className="w-12 py-[9px] pl-2 pr-4">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {shown.map((row) => {
                const { check, state } = row;
                const ran = actions.ranNow[check.id];
                const request = requestText(check);
                return [
                  <tr key={check.id} className="border-hair border-t">
                    <td className="py-[13px] pl-4 pr-2 align-baseline">
                      <span
                        title={check.name}
                        className="text-ink block min-w-0 truncate font-medium"
                      >
                        {check.name}
                      </span>
                      <span
                        title={request}
                        className="text-ink-mid block min-w-0 truncate font-mono text-[11px] xl:hidden"
                      >
                        {request}
                      </span>
                    </td>
                    <td className="hidden px-2 py-[13px] align-baseline xl:table-cell">
                      <span
                        title={check.url}
                        className="text-ink-sec block min-w-0 truncate font-mono text-[11px]"
                      >
                        {request}
                      </span>
                    </td>
                    <td className="text-ink-sec hidden whitespace-nowrap px-2 py-[13px] align-baseline xl:table-cell">
                      {everyText(check.intervalSeconds)}
                    </td>
                    <td className="hidden px-2 py-[13px] align-baseline tabular-nums lg:table-cell">
                      <span title={lastRunNote(check)} className="text-ink block truncate">
                        {lastRunText(check, now)}
                      </span>
                    </td>
                    <td className="px-2 py-[13px] align-baseline">
                      <StateWord state={state.look} word={state.word} note={state.note} />
                    </td>
                    <td className="hidden px-2 py-[13px] align-middle md:table-cell">
                      <RunStrip
                        loading={runs.isPending ? runs.fetchStatus !== 'idle' : false}
                        // A failed refresh keeps the last answer: never draw it as current.
                        slots={
                          runs.isError || !runs.data
                            ? undefined
                            : (runs.data.byCheck.get(check.id) ?? NO_RUNS)
                        }
                        start={runs.data?.start ?? 0}
                      />
                    </td>
                    <td className="hidden min-w-0 px-2 py-[13px] align-baseline lg:table-cell">
                      {sendsTo(row)}
                    </td>
                    <td className="py-[9px] pl-2 pr-4 text-right align-middle">
                      {canConfigure ? <CheckMenu check={check} actions={actions} /> : null}
                    </td>
                  </tr>,
                  ran ? (
                    <tr key={`${check.id}-ran`}>
                      <td
                        colSpan={8}
                        aria-live="polite"
                        className="px-4 pb-3 pt-0 text-[11px] tabular-nums"
                      >
                        <RanNowLine
                          ran={ran}
                          now={now}
                          onRetry={() => void actions.runNow(check)}
                        />
                      </td>
                    </tr>
                  ) : null,
                ];
              })}
            </tbody>
          </table>
        </div>
      </section>
    );
  }

  const asked = actions.ask?.check;
  const askedRule = asked?.alertMonitorId ? rulesById.get(asked.alertMonitorId) : undefined;
  return (
    <>
      <PageHeader title="Monitors" tabs={tabs} controls={controls} />
      {body}
      <CheckAskDialog
        actions={actions}
        rule={askedRule}
        // A failed refresh keeps the last read, which may miss a firing opened since: unknown.
        openFirings={
          openFirings.isError ? undefined : openFiringsOf(openFirings.data, asked?.alertMonitorId)
        }
        groupsById={groupsById}
      />
    </>
  );
}
