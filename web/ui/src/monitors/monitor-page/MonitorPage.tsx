import { useMonitors } from '../source';
import type { Monitor } from '../models';
import { useState, type ReactNode } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import { outlinedButton } from '../../redesign/classes';
import { PageHeader } from '../../redesign/PageHeader';
import { SidePanelLayout } from '../../redesign/SidePanel';
import { ErrorState, LoadingState } from '../../redesign/states';
import { useSidePanelParam } from '../../redesign/useSidePanelParam';
import { useTimeRange } from '../../redesign/useTimeRange';
import { useMinuteClock } from '../../redesign/useMinuteClock';
import { cn } from '../../cn';
import { FIRING_PARAM, firingHref } from '../firing-panel/firing-link';
import { isOpenFiring } from '../firing-panel/firing-view';
import { FiringPanel } from '../firing-panel/FiringPanel';
import { ResolveDialog } from '../firing-panel/ResolveDialog';
import { kindPill, monitorRuleText } from '../shared/monitor-facts';
import { MONITOR_STATE_WORDS, monitorStateOf } from '../shared/monitor-state';
import { SendsTo } from '../shared/SendsTo';
import { SeverityWord } from '../shared/SeverityMark';
import { silenceNote } from '../shared/silence';
import { StateWord } from '../shared/StateWord';
import {
  checkedText,
  monitorBanners,
  openNote,
  type HistoryFiring,
  type MonitorBanner,
} from './monitor-page-view';
import { MonitorActions } from './MonitorActions';
import { MonitorCharts } from './MonitorCharts';
import { MonitorFirings } from './MonitorFirings';
import { useMonitorHistory } from './useMonitorHistory';

const BACK = { label: 'Monitors', to: '/monitors' };

export function MonitorPage() {
  const { monitorId = '' } = useParams<{ monitorId: string }>();
  const navigate = useNavigate();
  const panel = useSidePanelParam(FIRING_PARAM);
  const { useMonitor, errorStatus, errorDetail } = useMonitors();
  const read = useMonitor(monitorId, Boolean(monitorId), true);
  const panelNode = panel.value ? (
    <FiringPanel
      key={panel.value}
      monitorId={monitorId}
      firingId={panel.value}
      onClose={panel.close}
      onOpenFiring={(firing) => {
        if (firing.monitorId === monitorId) {
          panel.open(firing.id);
        } else {
          void navigate(firingHref(firing.monitorId, firing.id));
        }
      }}
    />
  ) : null;

  if (!read.data) {
    const gone = errorStatus(read.error) === 404;
    return (
      <SidePanelLayout panel={panelNode}>
        <PageHeader back={BACK} title="Monitor" />
        {read.isError ? (
          <ErrorState
            error={read.error}
            detail={errorDetail?.(read.error)}
            title={gone ? 'This monitor is not there any more' : 'Could not load this monitor'}
            onRetry={gone ? undefined : () => void read.refetch()}
            retrying={read.isFetching}
          />
        ) : (
          <LoadingState label="Loading the monitor" />
        )}
      </SidePanelLayout>
    );
  }
  return (
    <SidePanelLayout panel={panelNode}>
      <MonitorBody
        monitor={read.data}
        refreshFailed={read.isRefetchError}
        onRetry={() => void read.refetch()}
        selectedFiring={panel.value}
        onOpenFiring={panel.open}
      />
    </SidePanelLayout>
  );
}

function MonitorBody({
  monitor,
  refreshFailed,
  onRetry,
  selectedFiring,
  onOpenFiring,
}: {
  monitor: Monitor;
  refreshFailed: boolean;
  onRetry: () => void;
  selectedFiring: string | null;
  onOpenFiring: (firingId: string) => void;
}) {
  const time = useTimeRange({ defaultRange: '4h' });
  const { alerts, gaps } = useMonitorHistory(monitor.id);
  const { useGroups, exploreHref: explore, useFiringWrites } = useMonitors();
  const writes = useFiringWrites();
  const groupsById = useGroups();
  const [resolving, setResolving] = useState<HistoryFiring | null>(null);
  // Its state, how long firings have lasted and the 30 days move on with the clock; the charts keep
  // the window they were given (`time`).
  const now = Date.parse(useMinuteClock());
  const openFirings = (alerts.data?.firings ?? []).filter(isOpenFiring);
  const state = monitorStateOf(monitor, now);
  let note: string | undefined;
  if (state === 'silenced' && monitor.silencedUntil) {
    note = silenceNote(monitor.silencedUntil, now);
  } else if (state === 'firing' || state === 'recovering') {
    note = openNote(openFirings, now);
  }
  const kind = kindPill(monitor);
  const exploreHref = explore?.(monitor, time.window) ?? null;
  const banners = monitorBanners(monitor, alerts.data?.firings, now);

  return (
    <div className="flex min-w-0 flex-col pb-12">
      <PageHeader
        back={BACK}
        title={monitor.name}
        mark={
          kind ? (
            <span className="border-edge text-ink-mid shrink-0 rounded-full border px-1.5 text-[10px] leading-4">
              {kind}
            </span>
          ) : undefined
        }
        actions={
          <MonitorActions
            monitor={monitor}
            now={now}
            open={{
              count: openFirings.length,
              known: Boolean(alerts.data?.allOpen),
            }}
          />
        }
      />
      {refreshFailed ? (
        <p role="alert" className="text-ink-mid m-0 pt-2 text-[11px]">
          Could not refresh this monitor; showing it as last loaded.{' '}
          <button type="button" onClick={onRetry} className="text-ink underline">
            Try again
          </button>
        </p>
      ) : null}

      <dl className="m-0 grid grid-cols-2 gap-x-6 gap-y-3.5 pt-4 text-[12px] md:grid-cols-[repeat(3,minmax(0,1fr))] lg:grid-cols-[minmax(0,0.8fr)_minmax(0,0.8fr)_minmax(0,1.6fr)_minmax(0,1.2fr)_minmax(0,1fr)]">
        <Fact label="State">
          <StateWord state={state} word={MONITOR_STATE_WORDS[state]} note={note} />
        </Fact>
        <Fact label="Severity">
          <SeverityWord severity={monitor.severity} />
        </Fact>
        <Fact label="Fires when">
          <span className="block truncate" title={monitorRuleText(monitor) ?? undefined}>
            {monitorRuleText(monitor) ?? '—'}
          </span>
        </Fact>
        <Fact label="Sends to">
          <SendsTo monitor={monitor} groupsById={groupsById} />
        </Fact>
        <Fact label="Checked">
          <span className="block truncate tabular-nums">{checkedText(monitor, now)}</span>
        </Fact>
      </dl>

      {exploreHref ? (
        <div className="flex flex-wrap gap-x-[18px] gap-y-1.5 pt-3 text-[12px]">
          <Link
            to={exploreHref}
            className="text-ink-sec hover:text-ink inline-flex items-center gap-1"
          >
            Open in Explore
            <ExternalMark />
          </Link>
        </div>
      ) : null}

      {banners.length > 0 ? (
        <div className="flex flex-col gap-2 pt-4">
          {banners.map((banner) => (
            <Banner key={banner.kind} banner={banner} exploreHref={exploreHref} />
          ))}
        </div>
      ) : null}

      <MonitorCharts monitor={monitor} time={time} alerts={alerts.data?.firings} />
      <MonitorFirings
        monitor={monitor}
        alerts={alerts}
        gaps={gaps}
        now={now}
        selectedId={selectedFiring}
        onOpen={onOpenFiring}
        onResolve={writes ? setResolving : undefined}
      />
      {resolving && writes ? (
        <ResolveDialog
          writes={writes}
          onOpenChange={(next) => {
            if (!next) {
              setResolving(null);
            }
          }}
          monitorId={monitor.id}
          monitorName={monitor.name}
          firing={resolving}
        />
      ) : null}
    </div>
  );
}

function Banner({ banner, exploreHref }: { banner: MonitorBanner; exploreHref: string | null }) {
  const { groupsHref } = useMonitors();
  let action: ReactNode = null;
  if (banner.kind === 'delivery' && groupsHref) {
    action = (
      <Link to={groupsHref()} className={cn(outlinedButton, 'h-6 px-2.5 font-normal')}>
        Open groups
      </Link>
    );
  } else if (exploreHref) {
    action = (
      <Link to={exploreHref} className={cn(outlinedButton, 'h-6 px-2.5 font-normal')}>
        Open in Explore
      </Link>
    );
  }
  return (
    <div
      role={banner.kind === 'cant-run' ? 'alert' : undefined}
      className="border-edge flex flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-[8px] border px-3.5 py-2.5 text-[12px]"
    >
      <span className="min-w-0">
        <span className="font-semibold">{banner.strong}</span>{' '}
        <span className="text-ink-sec break-words">{banner.text}</span>
      </span>
      {action}
    </div>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex min-w-0 flex-col gap-1">
      <dt className="text-ink-mid text-[11px] leading-4">{label}</dt>
      <dd className="m-0 flex min-h-5 min-w-0 items-center">{children}</dd>
    </div>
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
