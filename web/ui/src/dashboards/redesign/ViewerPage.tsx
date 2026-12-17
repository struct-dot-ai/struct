import { type ReactNode, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { House } from 'lucide-react';
import { useLocation } from 'react-router-dom';
import type { DashboardScope } from '../source';
import { focusRing } from '../../redesign/classes';
import { MoreMenuItem } from '../../redesign/MoreMenu';
import { type PageBack, PageHeader } from '../../redesign/PageHeader';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import type { DashboardV1, TimeRange } from '../dashboard-v1';
import { RouteBuilder } from '../routes';
import { useDashboards } from '../source';
import { cn } from '../../cn';
import { useDashboardView } from '../dashboard-view';
import { pickerSource, readWindow, writeChoice, writeWindow } from '../dashboard-view-state';
import { DashboardInteractionContext, type MarkKinds } from './DashboardInteractionContext';
import { addPanelHref } from './editor-explore';
import { ArrangePage } from './EditorArrange';
import { EditInExploreItems } from './EditorPanelItems';
import { maySave, useArrange } from './useArrange';
import { useViewerHome } from './useViewerHome';
import { useViewerInteractions } from './useViewerInteractions';
import { type ViewerDocument, viewerDocument } from './viewer-format';
import { layoutTabs, readTab, TAB_PARAM, writeTab } from './viewer-layout';
import { ViewerMarks, ViewerZoomBack } from './ViewerChartControls';
import {
  ViewerAutoRefresh,
  ViewerRefresh,
  ViewerTimeRange,
  ViewerVariable,
} from './ViewerControls';
import { ViewerHistory } from './ViewerHistory';
import {
  type FullScreenPanel,
  type ViewerLayoutState,
  ViewerPanel,
  ViewerTabPanel,
} from './ViewerLayout';
import { ViewerMenu } from './ViewerMenu';
import type { DashboardActionRequest } from '../actions/dashboard-actions';
import type { useDashboardHistory } from '../actions/useDashboardHistory';
import type { DashboardDetail } from '../models';
import type { DashboardSummary } from '../models';

type SetSearch = (update: (params: URLSearchParams) => URLSearchParams) => void;

/** The back link: where the person came from when the page that sent them said so
 * (`navigate(to, { state: { back: { label, to } } })`), else the Dashboards list. */
function backLink(state: unknown): PageBack {
  const back = (state as { back?: { label?: unknown; to?: unknown } } | null)?.back;
  if (back && typeof back.label === 'string' && typeof back.to === 'string') {
    return { label: back.label, to: back.to };
  }
  return { label: 'Dashboards', to: RouteBuilder.DASHBOARDS() };
}

const fullHeight = 'max(320px, calc(100dvh - 280px))';
const NO_MARKS: MarkKinds = { deploys: false, firings: false };
const ALL_MARKS: MarkKinds = { deploys: true, firings: true };
const noteClass = 'flex flex-wrap items-center gap-x-3 gap-y-1 pb-3 text-[11px] text-ink-mid';
const noteButton = cn(
  'cursor-pointer border-0 bg-transparent p-0 text-[11px] text-ink underline underline-offset-2',
  focusRing
);

/**
 * A dashboard document shown and read: the header with its controls line (tabs, variables, time
 * range, Refresh, auto refresh), then the open tab, or one panel full screen.
 */
export function ViewerContent({
  dashboard,
  dashboardId,
  read,
  search,
  setSearch,
  showCurrentMonitorEvidence = false,
  header,
  notices,
  registerRefresh,
  editable = false,
  workspaceMarks = NO_MARKS,
}: {
  dashboard: ViewerDocument;
  dashboardId?: string;
  read: DashboardActionRequest;
  search: URLSearchParams;
  setSearch: SetSearch;
  showCurrentMonitorEvidence?: boolean;
  /** The title line; the document's title alone when left out. */
  header?: { title: string; back?: PageBack; mark?: ReactNode; actions?: ReactNode };
  notices?: ReactNode;
  /** Hands the dashboard's menu this view's Refresh. */
  registerRefresh?: (refresh: () => void) => void;
  /** The person may save this dashboard: its panels offer Edit in Explore. */
  editable?: boolean;
  /** The workspace's marks the time charts may show: its deploys, and its firings with
   * Observability. None when left out: nothing is read for them and there is no Marks switch. */
  workspaceMarks?: MarkKinds;
}) {
  const view = useDashboardView({
    dashboard,
    dashboardId,
    read,
    search,
    showCurrentMonitorEvidence,
  });
  useEffect(() => registerRefresh?.(view.refresh));
  const tabs = layoutTabs(dashboard);
  const open = readTab(search, tabs);
  const tab = tabs[open];
  const [toggles, setToggles] = useState<Record<string, boolean>>({});
  const [full, setFull] = useState<(FullScreenPanel & { tab: string }) | null>(null);
  const fullHere = full?.tab === tab.key ? full : null;
  useEffect(() => {
    if (!fullHere) {
      return;
    }
    const close = (event: KeyboardEvent) => {
      const inside = window.document.activeElement?.closest(
        '[role="menu"], [role="dialog"], [role="alertdialog"], [role="listbox"]'
      );
      if (event.key === 'Escape' && !event.defaultPrevented && !inside) {
        setFull(null);
      }
    };
    window.document.addEventListener('keydown', close);
    return () => window.document.removeEventListener('keydown', close);
  }, [fullHere]);
  const setTime = (time: TimeRange) =>
    setSearch((params) => writeWindow(params, time, dashboard.time));
  const interaction = useViewerInteractions({
    time: view.time,
    setTime,
    read,
    openId: view.scope.openId,
    generation: view.scope.generation,
    tick: view.tick,
    offered: workspaceMarks,
  });
  const state: ViewerLayoutState = {
    document: dashboard,
    view,
    collapsed: (section) => toggles[section.key] ?? section.collapsed,
    toggle: (section) =>
      setToggles((prior) => ({
        ...prior,
        [section.key]: !(prior[section.key] ?? section.collapsed),
      })),
    openFullScreen: (panel) => setFull({ ...panel, tab: tab.key }),
    panelItems:
      editable && dashboardId
        ? (node) => (
            <EditInExploreItems
              dashboardId={dashboardId}
              document={dashboard}
              node={node}
              time={node.panel?.time ?? view.time}
            />
          )
        : undefined,
  };
  const fullPanel = fullHere ? dashboard.panels[fullHere.id] : undefined;
  const fullName = fullHere
    ? [fullPanel?.title ?? fullHere.id, fullHere.copy ? String(fullHere.copy.value) : null]
        .filter(Boolean)
        .join(' · ')
    : '';
  const tabBar =
    tabs.length > 1 ? (
      <div role="tablist" aria-label="Dashboard tabs" className="flex flex-wrap items-center gap-1">
        {tabs.map((item, index) => (
          <button
            key={item.key}
            type="button"
            role="tab"
            aria-selected={index === open}
            onClick={() => {
              setFull(null);
              setSearch((params) => writeTab(params, tabs, index));
            }}
            className={cn(
              'inline-flex h-8 cursor-pointer items-center rounded-[6px] border-0 px-3 text-[12px] transition-colors',
              index === open
                ? 'bg-fill-selected text-ink font-medium'
                : 'text-ink-mid hover:bg-fill-hover hover:text-ink bg-transparent',
              focusRing
            )}
          >
            {item.title}
          </button>
        ))}
      </div>
    ) : undefined;
  const controls = (
    <>
      {view.variables.map((variable, index) => (
        <ViewerVariable
          key={variable.name}
          variable={variable}
          source={pickerSource(dashboard.queries, variable.name)}
          time={view.time}
          value={view.choices[index].value}
          scope={view.scope}
          change={(value) => setSearch((params) => writeChoice(params, variable, value))}
        />
      ))}
      <ViewerTimeRange time={view.time} change={setTime} />
      <ViewerZoomBack />
      <ViewerMarks />
      <ViewerRefresh onRefresh={view.refresh} />
      <ViewerAutoRefresh value={view.auto} change={view.setAuto} />
    </>
  );
  return (
    <DashboardInteractionContext.Provider value={interaction}>
      <PageHeader {...(header ?? { title: dashboard.title })} tabs={tabBar} controls={controls} />
      {notices}
      {fullHere ? (
        <div role="status" className={noteClass}>
          <span>Full screen: {fullName}</span>
          <button type="button" className={noteButton} onClick={() => setFull(null)}>
            Close full screen
          </button>
        </div>
      ) : null}
      <div
        role={tabs.length > 1 ? 'tabpanel' : undefined}
        aria-label={tabs.length > 1 ? tab.title : undefined}
        className="md:-mx-5"
      >
        {fullHere ? (
          <div className="border-hair flex border-t">
            <ViewerPanel
              node={{ key: fullHere.key, id: fullHere.id, panel: fullPanel, minHeight: 0 }}
              state={state}
              copy={fullHere.copy}
              minHeight={fullHeight}
              fullScreen
              onFullScreen={() => setFull(null)}
            />
          </div>
        ) : (
          <ViewerTabPanel key={tab.key} tab={tab} state={state} />
        )}
      </div>
    </DashboardInteractionContext.Provider>
  );
}

export type RedesignedDashboardProps = {
  scope: DashboardScope;
  summary: DashboardSummary;
  /** The latest version, as read. */
  document: DashboardV1;
  history: ReturnType<typeof useDashboardHistory>;
  search: URLSearchParams;
  setSearch: SetSearch;
  read: DashboardActionRequest;
  userId: string | null | undefined;
  isWorkspaceAdmin: boolean;
  /** The workspace's home dashboard opened at `/`: no back link. */
  home?: boolean;
  onVisibilityChange: (detail: DashboardDetail) => void;
  onDelete: (summary: DashboardSummary) => void;
};

/**
 * One dashboard, redesigned: the title with a small back link above it, the three-dots
 * menu, the tabs, variables, time range, Refresh and auto refresh, the layout, History beside the
 * page and one panel full screen. `main`'s viewer reads, refreshes and writes underneath.
 */
export function RedesignedDashboard({
  scope,
  summary,
  document: latest,
  history,
  search,
  setSearch,
  read,
  userId,
  isWorkspaceAdmin,
  home = false,
  onVisibilityChange,
  onDelete,
}: RedesignedDashboardProps) {
  const location = useLocation();
  const homeDashboard = useViewerHome({ scope, read, summary, isWorkspaceAdmin });
  const marks = useDashboards().marks ?? ALL_MARKS;
  const refresh = useRef<(() => void) | undefined>(undefined);
  const notice = useRef<HTMLParagraphElement>(null);
  const { selection } = history;
  const previewVersion = selection?.version;
  const shown = selection ? history.preview.data : latest;
  const showing = Boolean(shown && !history.returning);
  // The notice says which version is shown; it takes the focus when a version opens, and again
  // once that version's page replaces the loading state (the notice moves with it).
  useLayoutEffect(() => {
    if (previewVersion !== undefined) {
      notice.current?.focus();
    }
  }, [previewVersion, showing]);
  const latestTabs = layoutTabs(viewerDocument(latest));
  const openTab = readTab(search, latestTabs);
  const arrange = useArrange({
    summary,
    read,
    // The page opens on the tab that was open while arranging, under its saved name.
    onSaved: (_result, draft) =>
      setSearch((params) => writeTab(params, layoutTabs(draft.document), draft.tab)),
  });
  const canArrange =
    maySave(summary, userId) &&
    !selection &&
    !history.open &&
    !history.returning &&
    !history.pending;
  const time = readWindow(search, latest.time);
  const header = {
    title: shown?.title ?? latest.title,
    back: home ? undefined : backLink(location.state),
    mark: homeDashboard?.isHome ? (
      <span
        role="img"
        aria-label="Workspace home"
        title="Workspace home"
        className="text-ink-muted"
      >
        <House aria-hidden="true" className="size-3.5" />
      </span>
    ) : undefined,
    actions: (
      <ViewerMenu
        key={summary.id}
        dashboard={summary}
        document={latest}
        search={search}
        linkParams={openTab > 0 ? { [TAB_PARAM]: latestTabs[openTab].title } : undefined}
        userId={userId}
        isWorkspaceAdmin={isWorkspaceAdmin}
        request={read}
        readOnly={history.open || history.returning || history.pending}
        onVisibilityChange={onVisibilityChange}
        onDelete={onDelete}
        onRefresh={() => refresh.current?.()}
        onHistory={() => void history.changeOpen(true)}
        home={homeDashboard}
        extraItems={
          canArrange ? (
            <MoreMenuItem disabled={arrange.opening} onSelect={() => void arrange.start(openTab)}>
              Arrange panels
            </MoreMenuItem>
          ) : undefined
        }
      />
    ),
  };
  const notices = selection ? (
    <div className={noteClass}>
      <p ref={notice} tabIndex={-1} role="status" className="m-0 outline-none">
        Viewing v{selection.version} · Read-only
      </p>
      <button type="button" className={noteButton} onClick={() => void history.changeOpen(false)}>
        Back to the current version
      </button>
    </div>
  ) : null;
  let body: ReactNode;
  if (arrange.draft) {
    body = (
      <ArrangePage
        arrange={{ ...arrange, draft: arrange.draft }}
        dashboardId={summary.id}
        read={read}
        search={search}
        header={{ title: header.title, back: header.back, mark: header.mark }}
        addPanelHref={(at) => addPanelHref(summary.id, time, at)}
      />
    );
  } else if (shown && showing) {
    body = (
      <ViewerContent
        key={selection ? `preview:${selection.version}` : `latest:${summary.latestVersion}`}
        dashboard={viewerDocument(shown)}
        dashboardId={summary.id}
        read={read}
        search={selection?.search ?? search}
        setSearch={selection ? history.changeSearch : setSearch}
        showCurrentMonitorEvidence={selection === undefined}
        editable={canArrange}
        header={header}
        notices={notices}
        registerRefresh={(next) => {
          refresh.current = next;
        }}
        workspaceMarks={marks}
      />
    );
  } else {
    body = (
      <>
        <PageHeader {...header} />
        {notices}
        {selection && history.preview.isError ? (
          <ErrorState
            size="pane"
            error
            title={`Could not open v${selection.version}.`}
            onRetry={() => void history.preview.refetch()}
          />
        ) : (
          <LoadingState size="pane" label="Loading dashboard" />
        )}
      </>
    );
  }
  return (
    // History sits beside the page from 1024 px, at its top; on a narrower screen it comes first.
    <div className="flex flex-col-reverse lg:flex-row lg:items-start">
      <div className="min-w-0 lg:flex-1">{body}</div>
      {history.open ? (
        <ViewerHistory state={history} latestVersion={summary.latestVersion} />
      ) : null}
    </div>
  );
}

/** A dashboard that could not be read: gone or not shared (no retry), or a failed read (retry). */
export function RedesignedDashboardFailure({
  unavailable,
  reloading,
  retry,
}: {
  unavailable: boolean;
  reloading: boolean;
  retry: () => void;
}) {
  return (
    <div>
      <PageHeader title="Dashboard" back={{ label: 'Dashboards', to: RouteBuilder.DASHBOARDS() }} />
      {unavailable ? (
        <div role="alert">
          <EmptyState title="Dashboard not found, or you don't have access." />
        </div>
      ) : (
        <ErrorState
          error
          title={`Could not ${reloading ? 'reload' : 'open'} this dashboard.`}
          onRetry={retry}
        />
      )}
    </div>
  );
}
