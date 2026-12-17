import { useMonitors } from '../source';
import type { Monitor, MonitorFiringDetail } from '../models';
import { useState, type ReactNode } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import { outlinedButton } from '../../redesign/classes';
import { SidePanel } from '../../redesign/SidePanel';
import { ErrorState, LoadingState } from '../../redesign/states';
import type { TimeWindow } from '../../redesign/timeWords';
import { cn } from '../../cn';
import { monitorRuleText } from '../shared/monitor-facts';
import { groupPoints } from '../shared/monitor-series';
import { firingStateWord, MONITOR_STATE_WORDS, monitorStateOf } from '../shared/monitor-state';
import { monitorLimit, monitorValueFormatter } from '../shared/monitor-values';
import { StateWord } from '../shared/StateWord';
import { durationWords, utcClock } from '../shared/time';
import { useKeptData } from '../shared/useKeptData';
import { ValueChart } from '../shared/ValueChart';
import { firingHref, groupWords } from './firing-link';
import { ResolveDialog } from './ResolveDialog';
import {
  firingLasted,
  firingWindow,
  firingNote,
  firingTitle,
  howItEnded,
  isOpenFiring,
  readFiringFacts,
  resolveReason,
  sendKind,
  sendWhen,
  sendWhere,
} from './firing-view';
import type { ValueSpan } from '../shared/value-chart-spec';

export type FiringPanelProps = {
  /** The monitor the firing belongs to. */
  monitorId: string;
  /** The firing to show: `?firing=` on the monitor's page, or a row of the Firings tab. */
  firingId: string;
  /** Closes the panel (drops `?firing=`). */
  onClose: () => void;
  /**
   * Opens another firing (an earlier one of the same group, or one that fired at the same time).
   * Without it, those links go to that firing's monitor page with the panel open.
   */
  onOpenFiring?: (firing: { monitorId: string; id: string }) => void;
};

/** Re-send and Resolve are offered on open alerts; a pending or failed check has told nobody. */
const RESENDABLE = new Set(['firing', 'recovering']);

export function FiringPanel({ monitorId, firingId, onClose, onOpenFiring }: FiringPanelProps) {
  const { useFiring, errorStatus, errorDetail } = useMonitors();
  const read = useFiring(monitorId, firingId);
  const detail = read.data;
  if (!detail) {
    const gone = errorStatus(read.error) === 404;
    return (
      <SidePanel title="Firing" onClose={onClose}>
        {read.isError ? (
          <ErrorState
            size="panel"
            error={read.error}
            detail={errorDetail?.(read.error)}
            title={gone ? 'This firing is not there any more' : 'Could not load this firing'}
            onRetry={gone ? undefined : () => void read.refetch()}
            retrying={read.isFetching}
          />
        ) : (
          <LoadingState size="panel" label="Loading the firing" />
        )}
      </SidePanel>
    );
  }
  return (
    <FiringPanelBody
      detail={detail}
      refreshFailed={read.isRefetchError}
      onRetry={() => void read.refetch()}
      onClose={onClose}
      onOpenFiring={onOpenFiring}
    />
  );
}

function FiringPanelBody({
  detail,
  refreshFailed,
  onRetry,
  onClose,
  onOpenFiring,
}: {
  detail: MonitorFiringDetail;
  refreshFailed: boolean;
  onRetry: () => void;
  onClose: () => void;
  onOpenFiring?: FiringPanelProps['onOpenFiring'];
}) {
  const navigate = useNavigate();
  const { firing } = detail;
  const now = Date.now();
  const {
    useMonitor,
    useFiringWrites,
    toast,
    groupsHref,
    issueHref,
    exploreHref: explore,
  } = useMonitors();
  const monitorRead = useMonitor(firing.monitorId, !firing.monitorDeleted, false);
  const monitor = monitorRead.data;
  const writes = useFiringWrites();
  const [resolving, setResolving] = useState(false);
  const [sentAgainAt, setSentAgainAt] = useState<number | null>(null);

  const open = isOpenFiring(firing);
  const state = firingStateWord(firing);
  const group = groupWords(firing.groupDimensions);
  const note = firingNote(detail, now);
  const window = firingWindow(firing, now);
  const exploreHref = monitor ? explore?.(monitor, window) : null;
  const canResolve = writes && open && !firing.monitorDeleted;
  const canResend = writes && open && !firing.monitorDeleted && RESENDABLE.has(firing.state);

  const openFiring = (target: { monitorId: string; id: string }) => {
    if (onOpenFiring) {
      onOpenFiring(target);
    } else {
      void navigate(firingHref(target.monitorId, target.id));
    }
  };

  const resend = () => {
    if (!writes || writes.resending) {
      return;
    }
    void writes.resend(firing).then((result) => {
      if (!result) return;
      if (result.ok) {
        setSentAgainAt(Date.now());
      } else {
        toast.error(result.message);
      }
    });
  };

  const format = monitor ? monitorValueFormatter(monitor) : (value: number) => String(value);
  const facts = firingFacts(detail, monitor, format, now);
  const earlier = detail.earlierFirings ?? [];
  const also = detail.alsoFiring ?? [];
  const sends = detail.sends ?? [];

  return (
    <SidePanel
      title={firingTitle(firing, now)}
      label={`${firingTitle(firing, now)}, ${firing.monitorName}`}
      mark={
        group ? (
          <span className="border-edge min-w-0 max-w-[160px] shrink truncate rounded-full border px-[7px] py-px font-mono text-[11px]">
            {group}
          </span>
        ) : undefined
      }
      onClose={onClose}
    >
      <div className="flex flex-col text-[12px]">
        {refreshFailed ? (
          <p role="alert" className="text-ink-mid mb-2 text-[11px]">
            Could not refresh this firing; showing it as last loaded.{' '}
            <button type="button" onClick={onRetry} className="text-ink underline">
              Try again
            </button>
          </p>
        ) : null}
        {note ? (
          <div className="border-edge flex flex-col items-start gap-2 rounded-[8px] border px-3 py-2.5">
            <span>
              <span className="font-semibold">{note.strong}</span>{' '}
              <span className="text-ink-sec">{note.text}</span>
            </span>
            {note.groupId && groupsHref ? (
              <Link to={groupsHref(note.groupId)} className={cn(outlinedButton, 'h-6 px-2.5')}>
                Open groups
              </Link>
            ) : null}
          </div>
        ) : null}

        <div className="flex flex-wrap items-center gap-2 pb-3.5 pt-3">
          {canResolve ? (
            <button
              type="button"
              className={cn(outlinedButton, 'h-6 px-2.5 font-normal')}
              onClick={() => setResolving(true)}
            >
              Resolve
            </button>
          ) : null}
          {canResend ? (
            <button
              type="button"
              className={cn(outlinedButton, 'h-6 px-2.5 font-normal')}
              onClick={resend}
              disabled={writes?.resending}
            >
              Re-send
            </button>
          ) : null}
          {sentAgainAt !== null ? (
            <span className="text-ink-mid text-[11px] tabular-nums">
              {writes?.queued ? 'Queued for re-send' : 'Sent again'} {utcClock(sentAgainAt)}
            </span>
          ) : null}
          <span className="flex-1" />
          {exploreHref ? (
            <Link
              to={exploreHref}
              className="text-ink-mid hover:text-ink inline-flex items-center gap-1 whitespace-nowrap text-[11px]"
            >
              Open in Explore
              <ExternalMark />
            </Link>
          ) : null}
        </div>

        {monitor ? <FiringChart monitor={monitor} detail={detail} window={window} /> : null}

        <dl className="m-0 grid grid-cols-[96px_minmax(0,1fr)] items-baseline gap-x-3 gap-y-[7px] py-3.5">
          <dt className="text-ink-mid">State</dt>
          <dd className="m-0 min-w-0">
            <StateWord
              state={state.look}
              word={state.word}
              note={open ? firingLasted(firing, now) : undefined}
            />
          </dd>
          {facts.map(([label, value]) => (
            <Fact key={label} label={label}>
              {value}
            </Fact>
          ))}
        </dl>

        <Section title="What was sent">
          {sends.length === 0 ? (
            <p className="text-ink-mid m-0">Nothing sent.</p>
          ) : (
            sends.map((send) => (
              <div
                key={send.receiver}
                className="grid grid-cols-[96px_minmax(0,1fr)] items-baseline gap-3 py-1"
              >
                <span className="truncate font-medium">{send.groupName ?? 'Own channel'}</span>
                <span className="flex min-w-0 flex-col gap-px">
                  <span className="flex min-w-0 items-baseline gap-2">
                    <span className="truncate font-mono text-[11px]">{sendWhere(send)}</span>
                    <span className="text-ink-mid shrink-0 text-[11px]">{sendKind(send.kind)}</span>
                  </span>
                  <span
                    className={cn(
                      'text-[11px] tabular-nums',
                      send.status === 'failed' ? 'text-status' : 'text-ink-mid'
                    )}
                  >
                    {sendWhen(send, now)}
                  </span>
                </span>
              </div>
            ))
          )}
        </Section>

        {also.length > 0 ? (
          <Section title="Also firing">
            {also.map((item) => (
              <button
                key={item.id}
                type="button"
                onClick={() => openFiring({ monitorId: item.monitorId, id: item.id })}
                className="hover:bg-fill-hover grid w-full grid-cols-[minmax(0,1fr)_auto] items-baseline gap-3 rounded-[4px] py-1 text-left"
              >
                <span className="truncate">{item.monitorName}</span>
                <span className="text-ink-mid whitespace-nowrap text-[11px] tabular-nums">
                  {firingStateWord(item).word} {item.endedAt ? 'at' : 'since'}{' '}
                  {utcClock(Date.parse(item.endedAt ?? item.startedAt), now)}
                </span>
              </button>
            ))}
          </Section>
        ) : null}

        {detail.issue && issueHref ? (
          <Section title="Issue">
            <Link
              to={issueHref(detail.issue.id)}
              className="hover:bg-fill-hover grid w-full grid-cols-[minmax(0,1fr)_auto] items-baseline gap-3 rounded-[4px] py-1"
            >
              <span className="truncate">{detail.issue.title}</span>
              <span className="text-ink-mid whitespace-nowrap text-[11px]">
                {issueStatus(detail.issue.status)}
              </span>
            </Link>
          </Section>
        ) : null}

        {earlier.length > 0 ? (
          <Section title={group ? `Earlier in ${group}` : 'Earlier firings'}>
            {earlier.map((item) => {
              const peak = readFiringFacts(item).peak;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => openFiring({ monitorId: item.monitorId, id: item.id })}
                  className="hover:bg-fill-hover grid w-full grid-cols-[96px_64px_64px_minmax(0,1fr)] items-baseline gap-3 rounded-[4px] py-1 text-left text-[11px] tabular-nums"
                >
                  <span className="whitespace-nowrap">
                    {utcClock(Date.parse(item.startedAt), now)}
                  </span>
                  <span>{firingLasted(item, now)}</span>
                  <span className="truncate">{peak === null ? '' : format(peak)}</span>
                  <span className="text-ink-mid truncate">{howItEnded(item) ?? 'Open'}</span>
                </button>
              );
            })}
          </Section>
        ) : null}
      </div>
      {resolving && writes ? (
        <ResolveDialog
          writes={writes}
          onOpenChange={setResolving}
          monitorId={firing.monitorId}
          monitorName={firing.monitorName}
          firing={firing}
        />
      ) : null}
    </SidePanel>
  );
}

function firingFacts(
  detail: MonitorFiringDetail,
  monitor: Monitor | undefined,
  format: (value: number) => string,
  now: number
): Array<[string, string]> {
  const { firing } = detail;
  const rows: Array<[string, string]> = [];
  rows.push(['Started', utcClock(Date.parse(firing.startedAt), now)]);
  rows.push(['Ended', firing.endedAt ? utcClock(Date.parse(firing.endedAt), now) : 'Still open']);
  rows.push(['Lasted', firingLasted(firing, now)]);
  const values = readFiringFacts(firing);
  if (firing.missingSince) {
    rows.push(['Last data', utcClock(Date.parse(firing.missingSince), now)]);
    if (monitor?.noDataThresholdSeconds) {
      rows.push([
        'Alerts after',
        `${durationWords(monitor.noDataThresholdSeconds * 1000)} without data`,
      ]);
    }
  }
  // An expired group keeps its `missingSince`; it still shows the last value it reported.
  if (firing.state === 'expired' && values.current !== null) {
    rows.push(['Last value', format(values.current)]);
  } else if (!firing.missingSince && values.peak !== null) {
    rows.push(['Peak', format(values.peak)]);
  }
  const dimensions = Object.entries(firing.groupDimensions ?? {});
  if (dimensions.length > 0) {
    rows.push(['Group', dimensions.map(([key, value]) => `${key} ${String(value)}`).join(', ')]);
  }
  const how = howItEnded(firing);
  if (how) {
    rows.push(['How it ended', how]);
  }
  const reason = resolveReason(firing);
  if (reason) {
    rows.push(['Reason', reason]);
  }
  if (firing.monitorDeleted) {
    rows.push(['Monitor', `${firing.monitorName} (deleted)`]);
  } else if (monitor) {
    const rule = monitorRuleText(monitor);
    if (rule) {
      rows.push(['Rule', rule]);
    }
    if (!monitor.enabled || monitorStateOf(monitor, now) === 'silenced') {
      rows.push(['Monitor', MONITOR_STATE_WORDS[monitorStateOf(monitor, now)]]);
    }
  }
  return rows;
}

function issueStatus(status: string): string {
  const word = status.replace(/_/g, ' ');
  return word.charAt(0).toUpperCase() + word.slice(1);
}

/** The firing's value over its window, its group only, with the firing and any data gap shaded. */
function FiringChart({
  monitor,
  detail,
  window,
}: {
  monitor: Monitor;
  detail: MonitorFiringDetail;
  window: TimeWindow;
}) {
  const { firing } = detail;
  const { useSeries, errorDetail } = useMonitors();
  const series = useSeries(monitor.id, {
    start: new Date(window.from).toISOString(),
    end: new Date(window.to).toISOString(),
  });
  // The window follows the firing (it closes, the panel re-reads it), and writes re-read the chart:
  // a read that fails keeps the chart it had for this firing.
  const data = useKeptData(firing.id, series);
  if (!data) {
    return series.isError ? (
      <ErrorState
        size="panel"
        error={series.error}
        detail={errorDetail?.(series.error)}
        title="Could not load the chart"
        onRetry={() => void series.refetch()}
        retrying={series.isFetching}
      />
    ) : (
      <LoadingState size="panel" label="Loading the chart" />
    );
  }
  if (data.queryError) {
    return (
      <ErrorState
        size="panel"
        error={data.queryError}
        title="Its query failed"
        detail={data.queryError}
        onRetry={() => void series.refetch()}
        retrying={series.isFetching}
      />
    );
  }
  const points = groupPoints(data, firing.groupDimensions);
  // A refresh that failed keeps the chart as last loaded, and says so.
  const stale = series.isError ? (
    <p role="alert" className="text-ink-mid m-0 pb-1.5 text-[11px]">
      Could not refresh the chart; showing it as last loaded.{' '}
      <button type="button" onClick={() => void series.refetch()} className="text-ink underline">
        Try again
      </button>
    </p>
  ) : null;
  if (points === null) {
    return (
      <>
        {stale}
        <p className="border-hair text-ink-mid m-0 border-y py-6 text-center text-[11px]">
          No values in this window.
        </p>
      </>
    );
  }
  const started = Date.parse(firing.startedAt);
  const ended = firing.endedAt ? Date.parse(firing.endedAt) : window.to;
  const spans: ValueSpan[] = [{ from: started, to: ended, kind: 'firing' }];
  if (firing.missingSince) {
    spans.push({ from: Date.parse(firing.missingSince), to: ended, kind: 'gap' });
  }
  const limit = monitorLimit(monitor);
  return (
    <>
      {stale}
      <ValueChart
        window={window}
        name={groupWords(firing.groupDimensions) || monitor.name}
        points={points}
        limit={limit?.value ?? null}
        spans={spans}
        height={120}
        label={`${monitor.name} from ${utcClock(window.from)} to ${utcClock(window.to)} UTC, the firing shaded`}
      />
    </>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="border-hair border-t py-3.5 last:pb-0">
      <h3 className="m-0 pb-1.5 text-[12px] font-semibold">{title}</h3>
      {children}
    </section>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-ink-mid">{label}</dt>
      <dd className="m-0 min-w-0 break-words tabular-nums">{children}</dd>
    </>
  );
}

function ExternalMark() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5 flex-none">
      <path
        d="M4.5 2.5 H9.5 V7.5 M9.5 2.5 L3 9"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
