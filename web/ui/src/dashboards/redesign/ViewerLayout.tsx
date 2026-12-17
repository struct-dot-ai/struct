import type { CSSProperties, ReactNode } from 'react';
import { ChevronDown, ChevronRight } from 'lucide-react';
import { focusRing } from '../../redesign/classes';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import type { Variable } from '../dashboard-v1';
import { cn } from '../../cn';
import { usePickerValues } from '../dashboard-picker-values';
import { pickerOptions, pickerSource } from '../dashboard-view-state';
import { PanelViewKeyContext } from './DashboardInteractionContext';
import {
  type CellNode,
  copyChoices,
  expandRepeat,
  type PanelNode,
  repeatValues,
  repeatVariable,
  type RowNode,
  type Scalar,
  type SectionNode,
  type TabNode,
} from './viewer-layout';
import { ViewerPanelCard } from './ViewerPanelCard';
import type { ViewerDocument } from './viewer-format';
import type { useDashboardView } from '../dashboard-view';

/** A panel shown full screen: which one, and the value its repeat copy means, if any. */
export type FullScreenPanel = { key: string; id: string; copy?: SectionNode['copy'] };

/** What every part of the layout reads: the document, the open view and the page's own state. */
export type ViewerLayoutState = {
  document: ViewerDocument;
  view: ReturnType<typeof useDashboardView>;
  collapsed: (section: SectionNode) => boolean;
  toggle: (section: SectionNode) => void;
  openFullScreen: (panel: FullScreenPanel) => void;
  /** More entries for a panel's menu, such as the editor's Edit in Explore. */
  panelItems?: (node: PanelNode, copy: SectionNode['copy']) => ReactNode;
};

type PanelProps = {
  node: PanelNode;
  state: ViewerLayoutState;
  copy: SectionNode['copy'];
  className?: string;
  minHeight?: string;
  fullScreen?: boolean;
  onFullScreen?: () => void;
};

/** One panel of the layout: `main`'s card reads, the redesign draws. Unknown ids draw nothing. */
export function ViewerPanel({
  node,
  state,
  copy,
  className,
  minHeight,
  fullScreen,
  onFullScreen,
}: PanelProps) {
  const { panel } = node;
  if (!panel) {
    return null;
  }
  const { view, document } = state;
  const card = (
    <ViewerPanelCard
      title={panel.title ?? node.id}
      panel={panel}
      panelKey={node.id}
      time={panel.time ?? view.time}
      scope={view.scope}
      queries={document.queries}
      choices={copyChoices(view.choices, copy)}
      monitorRefresh={view.monitorRefresh}
      tick={view.tick}
      auto={view.autoOn}
      minHeight={minHeight ?? node.minHeight}
      fullScreen={fullScreen}
      extraItems={state.panelItems?.(node, copy)}
      onFullScreen={
        onFullScreen ?? (() => state.openFullScreen({ key: node.key, id: node.id, copy }))
      }
      className={className}
    />
  );
  // A panel's own view state (a series shown alone, a sort) is kept by its place in the layout.
  return <PanelViewKeyContext.Provider value={node.key}>{card}</PanelViewKeyContext.Provider>;
}

/**
 * The one place a cell is drawn: a single panel, or a stack of 2 to 4 panels as tall together as
 * the row's tallest cell. On a narrow screen the row is one column and a stack's panels follow in
 * order.
 */
export function ViewerCell({
  cell,
  first,
  state,
  copy,
}: {
  cell: CellNode;
  first: boolean;
  state: ViewerLayoutState;
  copy: SectionNode['copy'];
}) {
  return (
    <div
      data-cell={cell.key}
      data-stack={cell.stacked ? cell.panels.length : undefined}
      className={cn(
        'flex min-w-0 flex-col',
        !first && 'border-hair border-t md:border-l md:border-t-0'
      )}
    >
      {cell.panels.map((node, index) => (
        <ViewerPanel
          key={node.key}
          node={node}
          state={state}
          copy={copy}
          className={index > 0 ? 'border-hair border-t' : undefined}
        />
      ))}
    </div>
  );
}

export function ViewerRow({
  row,
  state,
  copy,
}: {
  row: RowNode;
  state: ViewerLayoutState;
  copy: SectionNode['copy'];
}) {
  // A share too small beside the row's largest weighs 0 (`gridRow`): that row stays one column, in
  // saved order, rather than draw a zero-width track.
  // A weight CSS cannot draw also stacks the row: not finite, or so small beside the row's largest
  // that its track would have no width.
  const weights = row.cells.map(({ weight }) => weight);
  const largest = Math.max(...weights.filter((weight) => Number.isFinite(weight)), 0);
  const stacked = weights.some(
    (weight) => !(weight > 0) || !Number.isFinite(weight) || largest / weight > 1e6
  );
  const template = row.cells.map(({ weight }) => `minmax(0,${weight}fr)`).join(' ');
  return (
    <div
      data-row={row.key}
      data-stacked={stacked || undefined}
      style={stacked ? undefined : ({ '--viewer-columns': template } as CSSProperties)}
      className={cn(
        'border-hair grid grid-cols-1 border-t',
        !stacked && 'md:[grid-template-columns:var(--viewer-columns)]'
      )}
    >
      {row.cells.map((cell, index) => (
        <ViewerCell key={cell.key} cell={cell} first={index === 0} state={state} copy={copy} />
      ))}
    </div>
  );
}

function SectionHeader({
  section,
  collapsed,
  toggle,
}: {
  section: SectionNode;
  collapsed: boolean;
  toggle?: () => void;
}) {
  const Chevron = collapsed ? ChevronRight : ChevronDown;
  const panels = section.rows.reduce(
    (count, row) => count + row.cells.reduce((sum, cell) => sum + cell.panels.length, 0),
    0
  );
  return (
    <h2 className="m-0">
      <button
        type="button"
        aria-expanded={!collapsed}
        onClick={toggle}
        className={cn(
          'flex w-full cursor-pointer items-center gap-2 border-0 bg-transparent px-5 pt-4 text-left text-[13px] font-medium',
          collapsed ? 'text-ink-mid pb-4' : 'text-ink pb-2.5',
          focusRing
        )}
      >
        <Chevron aria-hidden="true" className="size-3.5 shrink-0" />
        <span className="min-w-0 truncate">{section.title}</span>
        {collapsed ? (
          <span className="text-ink-mid shrink-0 text-[11px] font-normal">
            · {panels} {panels === 1 ? 'panel' : 'panels'} · loads when opened
          </span>
        ) : null}
      </button>
    </h2>
  );
}

/** A section: its header (none for a layout without sections) and, while open, its rows. A
 * collapsed section mounts no card, so it reads nothing until it opens. */
export function ViewerSection({
  section,
  state,
}: {
  section: SectionNode;
  state: ViewerLayoutState;
}) {
  const collapsed = state.collapsed(section);
  return (
    <section
      data-section={section.key}
      aria-label={section.title ?? undefined}
      className={cn(section.title !== null && 'border-edge border-t')}
    >
      {section.title !== null ? (
        <SectionHeader
          section={section}
          collapsed={collapsed}
          toggle={() => state.toggle(section)}
        />
      ) : null}
      {collapsed
        ? null
        : section.rows.map((row) => (
            <ViewerRow key={row.key} row={row} state={state} copy={section.copy} />
          ))}
    </section>
  );
}

function RepeatCopies({
  section,
  values,
  state,
}: {
  section: SectionNode;
  values: readonly Scalar[];
  state: ViewerLayoutState;
}) {
  if (values.length === 0) {
    return (
      <section data-section={section.key} className="border-edge border-t">
        <SectionHeader section={section} collapsed={false} />
        <EmptyState size="panel" title="No values" />
      </section>
    );
  }
  return (
    <>
      {expandRepeat(section, values).map((copy) => (
        <ViewerSection key={copy.key} section={copy} state={state} />
      ))}
    </>
  );
}

/** A repeated section whose variable is All: one copy per top value, read as its picker reads them
 *, through the same queue and limits. */
function RepeatFromTop({
  section,
  variable,
  max,
  state,
}: {
  section: SectionNode;
  variable: Variable;
  max: number;
  state: ViewerLayoutState;
}) {
  const source = pickerSource(state.document.queries, variable.name);
  const { values, read } = usePickerValues(state.view.scope, variable, source, state.view.time);
  // All repeats the discovered values in their order, without the saved defaults first.
  const options =
    values === undefined ? undefined : pickerOptions(variable, source.signal, values, 'all');
  const top = options
    ?.filter((option) => values?.includes(String(option)))
    .sort((a, b) => (values?.indexOf(String(a)) ?? 0) - (values?.indexOf(String(b)) ?? 0));
  const list = repeatValues('all', top, max);
  if (list === undefined && read.isError) {
    return (
      <section data-section={section.key} className="border-edge border-t">
        <SectionHeader section={section} collapsed={false} />
        <ErrorState
          error={read.error}
          size="panel"
          title={`Could not load ${variable.label ?? variable.name}`}
          onRetry={() => void read.refetch()}
          retrying={read.isFetching}
        />
      </section>
    );
  }
  if (list === undefined) {
    return (
      <section data-section={section.key} className="border-edge border-t">
        <SectionHeader section={section} collapsed={false} />
        <LoadingState size="panel" label={`Loading ${variable.label ?? variable.name}`} />
      </section>
    );
  }
  return <RepeatCopies section={section} values={list} state={state} />;
}

/** A section with `repeat`: one copy per selected value of its variable, at most `max`. */
export function ViewerRepeatedSection({
  section,
  state,
}: {
  section: SectionNode;
  state: ViewerLayoutState;
}) {
  const { view, document } = state;
  const variable = repeatVariable(document.variables, section.repeat);
  const index = variable ? view.variables.indexOf(variable) : -1;
  const choice = index >= 0 ? view.choices[index].value : undefined;
  if (!variable || !section.repeat || choice === undefined) {
    return <ViewerSection section={section} state={state} />;
  }
  if (choice === 'all') {
    return (
      <RepeatFromTop section={section} variable={variable} max={section.repeat.max} state={state} />
    );
  }
  return (
    <RepeatCopies
      section={section}
      values={repeatValues(choice, undefined, section.repeat.max) ?? []}
      state={state}
    />
  );
}

/** The open tab's sections. Only the open tab is mounted, so only it reads. */
export function ViewerTabPanel({ tab, state }: { tab: TabNode; state: ViewerLayoutState }) {
  return (
    <div data-tab={tab.key}>
      {tab.sections.map((section) =>
        section.repeat ? (
          <ViewerRepeatedSection key={section.key} section={section} state={state} />
        ) : (
          <ViewerSection key={section.key} section={section} state={state} />
        )
      )}
    </div>
  );
}
