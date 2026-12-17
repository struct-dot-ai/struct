import {
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from 'react';
import { GripVertical } from 'lucide-react';
import { useNavigate } from 'react-router-dom';
import { focusRing, outlinedButton, raisedSurface } from '../../redesign/classes';
import { MoreMenu, MoreMenuItem, MoreMenuSeparator } from '../../redesign/MoreMenu';
import { type PageBack, PageHeader } from '../../redesign/PageHeader';
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '../../redesign/alert-dialog';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '../../redesign/dropdown-menu';
import type { DashboardV1, SloPanel, Variable } from '../dashboard-v1';
import { cn } from '../../cn';
import { usePickerValues } from '../dashboard-picker-values';
import { useDashboardView } from '../dashboard-view';
import { pickerOptions, pickerSource } from '../dashboard-view-state';
import {
  addPanelOnly,
  addSection,
  addTab,
  type Drop,
  dropPanel,
  heightUnits,
  moveSection,
  movePanel,
  movePanelTo,
  moveTab,
  placeOf,
  plots,
  removeSection,
  removeTab,
  renameSection,
  renameTab,
  resizeBetween,
  resizePanel,
  type SectionAt,
  sectionChoices,
  setPanelHeight,
  setSectionCollapsed,
  stackPanel,
  stackTarget,
  unstackPanel,
} from './editor-layout';
import { SloPanelDialog } from './EditorSloPanel';
import {
  expandRepeat,
  layoutTabs,
  type PanelNode,
  repeatValues,
  repeatVariable,
  type RowNode,
  type Scalar,
  type SectionNode,
} from './viewer-layout';
import { type ViewerLayoutState, ViewerPanel, ViewerSection } from './ViewerLayout';
import type { Arrange } from './useArrange';
import type { DashboardActionRequest } from '../actions/dashboard-actions';

const HEIGHT_STEP_PX = 16;

const dashedButton = cn(
  'inline-flex h-8 shrink-0 cursor-pointer items-center rounded-[6px] border border-dashed border-edge-strong bg-transparent px-3 text-[12px] text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50',
  focusRing
);
const quietButton = cn(
  'inline-flex h-8 shrink-0 cursor-pointer items-center rounded-[6px] border border-transparent bg-transparent px-3 text-[11px] text-ink-mid transition-colors hover:text-ink disabled:pointer-events-none disabled:opacity-50',
  focusRing
);
const toolButton = cn(
  'inline-flex h-[22px] min-w-[22px] shrink-0 cursor-pointer items-center justify-center rounded-[4px] border-0 px-1.5 text-[11px] whitespace-nowrap transition-colors disabled:cursor-default disabled:text-ink-faint',
  focusRing
);
const noteClass = 'flex flex-wrap items-center gap-x-3 gap-y-1 pb-3 text-[11px]';

function Tool({
  label,
  title,
  onClick,
  pressed,
  disabled,
  gap,
}: {
  label: ReactNode;
  title: string;
  onClick: () => void;
  pressed?: boolean;
  disabled?: boolean;
  gap?: boolean;
}) {
  return (
    <button
      type="button"
      title={title}
      aria-label={title}
      data-tool={title}
      aria-pressed={pressed}
      disabled={disabled}
      onClick={(event) => {
        event.stopPropagation();
        onClick();
      }}
      className={cn(
        toolButton,
        gap && 'ml-1.5',
        pressed ? 'bg-ink text-on-ink' : 'text-ink hover:bg-fill-hover bg-transparent'
      )}
    >
      {label}
    </button>
  );
}

type Shared = {
  document: DashboardV1;
  update: Arrange['update'];
  selected: string | null;
  select: (id: string) => void;
  drag: { id: string; drop: Drop | null } | null;
  startDrag: (id: string, event: ReactPointerEvent) => void;
  startResize: (at: SectionAt & { row: number }, cell: number, event: ReactPointerEvent) => void;
  startHeight: (id: string, event: ReactPointerEvent) => void;
  state: ViewerLayoutState;
  addPanel: (at: SectionAt) => void;
  openTab: (tab: number) => void;
  /** Remembers the control a move was made with, to focus it again once the panel has
   * re-rendered elsewhere (null: its grip). */
  refocusLater: (id: string, tool: string | null) => void;
  /** The control to focus on panel `id`, once, or null. */
  refocusNow: (id: string) => { tool: string | null } | null;
  /** Whether the name field keyed `key` (`section:<tab>/<section>`, `tab:<tab>`) was just added
   * and takes focus, once. */
  focusName: (key: string) => boolean;
};

/** The buttons that make every move, on the selected panel, for a keyboard. */
function PanelTools({ id, shared }: { id: string; shared: Shared }) {
  const { document, update } = shared;
  const panel = document.panels[id];
  const units = heightUnits(panel?.height);
  const tool = (change: (d: DashboardV1) => DashboardV1) => ({
    onClick: () => update(change),
    disabled: change(document) === document,
  });
  const under = stackTarget(document, id);
  const stacked = unstackPanel(document, id) !== document;
  const here = placeOf(document, id);
  const elsewhere = sectionChoices(document).filter(
    (choice) => choice.tab !== here?.tab || choice.section !== here.section
  );
  return (
    <div
      role="toolbar"
      aria-label="Arrange this panel"
      className="bg-raised shadow-(--raised-shadow) absolute right-2.5 top-2 z-[6] flex items-center gap-0.5 rounded-[6px] p-[3px]"
      onClick={(event) => event.stopPropagation()}
      onClickCapture={(event) => {
        const tool = (event.target as Element).closest('[data-tool]')?.getAttribute('data-tool');
        if (tool) {
          shared.refocusLater(id, tool);
        }
      }}
    >
      <Tool label="←" title="Move left" {...tool((d) => movePanel(d, id, 'left'))} />
      <Tool label="→" title="Move right" {...tool((d) => movePanel(d, id, 'right'))} />
      <Tool label="↑" title="Move to the row above" {...tool((d) => movePanel(d, id, 'up'))} />
      <Tool label="↓" title="Move to the row below" {...tool((d) => movePanel(d, id, 'down'))} />
      <Tool label="−" title="Narrower" gap {...tool((d) => resizePanel(d, id, -1))} />
      <Tool label="+" title="Wider" {...tool((d) => resizePanel(d, id, 1))} />
      {plots(panel) ? (
        <>
          <Tool
            label="S"
            title="Small"
            gap
            pressed={units === 8}
            {...tool((d) => setPanelHeight(d, id, 's'))}
          />
          <Tool
            label="M"
            title="Medium"
            pressed={units === 12}
            {...tool((d) => setPanelHeight(d, id, 'm'))}
          />
          <Tool
            label="L"
            title="Large"
            pressed={units === 18}
            {...tool((d) => setPanelHeight(d, id, 'l'))}
          />
        </>
      ) : null}
      {stacked ? (
        <Tool
          label="Unstack"
          title="Take this panel out of the stack"
          gap
          {...tool((d) => unstackPanel(d, id))}
        />
      ) : (
        <Tool
          label="Stack"
          title="Stack this panel under the one on its left"
          gap
          onClick={() => under && update((d) => stackPanel(d, id, under))}
          disabled={!under}
        />
      )}
      {elsewhere.length > 0 ? (
        <MoreMenu variant="row" label="Move to another section" className="ml-1 size-[22px]">
          {elsewhere.map((choice) => (
            <MoreMenuItem
              key={`${choice.tab}/${choice.section}`}
              onSelect={() => {
                shared.refocusLater(id, null);
                update((d) => movePanelTo(d, id, choice));
                // Follow it to its tab.
                shared.openTab(choice.tab);
              }}
            >
              {choice.label || 'This dashboard'}
            </MoreMenuItem>
          ))}
        </MoreMenu>
      ) : null}
    </div>
  );
}

function Mark({ side }: { side: 'left' | 'right' | 'below' }) {
  return (
    <span
      aria-hidden="true"
      data-drop-mark={side}
      className={cn(
        'bg-ink pointer-events-none absolute z-[4] rounded-[2px]',
        side === 'below' ? 'inset-x-0 bottom-0 h-[3px]' : 'inset-y-0 w-[3px]',
        side === 'left' && 'left-0',
        side === 'right' && 'right-0'
      )}
    />
  );
}

function ArrangePanel({
  node,
  copy,
  shared,
  stackedBelow,
}: {
  node: PanelNode;
  copy: SectionNode['copy'];
  shared: Shared;
  stackedBelow: boolean;
}) {
  const { selected, drag } = shared;
  const picked = selected === node.id;
  const title = node.panel?.title ?? node.id;
  const root = useRef<HTMLDivElement>(null);
  // A move re-renders the panel in another cell: give focus back to the control that made it,
  // or to the grip when that control is now disabled or gone.
  useLayoutEffect(() => {
    const want = shared.refocusNow(node.id);
    if (!want || !root.current || root.current.contains(window.document.activeElement)) {
      return;
    }
    const tool = Array.from(root.current.querySelectorAll<HTMLButtonElement>('[data-tool]')).find(
      (button) => button.dataset.tool === want.tool && !button.disabled
    );
    (tool ?? root.current.querySelector<HTMLElement>('[data-grip]'))?.focus();
  });
  const drop = drag?.drop;
  let mark: 'left' | 'right' | 'below' | null = null;
  if (drop && drop.kind !== 'row' && drop.target === node.id) {
    mark = drop.kind === 'below' ? 'below' : drop.side;
  }
  return (
    <div
      ref={root}
      data-drop="panel"
      data-key={node.id}
      data-selected={picked || undefined}
      onClick={() => shared.select(node.id)}
      style={{
        outline: picked ? '1.5px solid var(--color-ink)' : '1px dashed var(--color-edge-strong)',
        outlineOffset: -5,
        opacity: drag?.id === node.id ? 0.35 : 1,
      }}
      className={cn(
        'relative flex min-w-0 flex-1 flex-col',
        stackedBelow && 'border-hair border-t'
      )}
    >
      <button
        type="button"
        aria-label={`Move ${title}`}
        data-grip=""
        title="Drag to move"
        onClick={(event) => {
          event.stopPropagation();
          shared.select(node.id);
        }}
        onPointerDown={(event) => shared.startDrag(node.id, event)}
        className={cn(
          'absolute left-1.5 top-1.5 z-[5] inline-flex size-5 cursor-grab touch-none items-center justify-center rounded-[4px] border-0 p-0',
          picked ? 'bg-fill-selected' : 'bg-transparent',
          focusRing
        )}
      >
        <GripVertical aria-hidden="true" className="text-ink-muted size-3" />
      </button>
      {picked ? <PanelTools id={node.id} shared={shared} /> : null}
      {mark ? <Mark side={mark} /> : null}
      {plots(node.panel) ? (
        <span
          role="separator"
          aria-orientation="horizontal"
          aria-label={`Height of ${title}`}
          title="Drag to change height"
          onPointerDown={(event) => shared.startHeight(node.id, event)}
          className="absolute inset-x-0 -bottom-1.5 z-[5] h-[13px] cursor-row-resize touch-none"
        >
          <span className="bg-ink absolute left-1/2 top-1 h-[5px] w-7 -translate-x-1/2 rounded-[3px] opacity-40" />
        </span>
      ) : null}
      <div inert className="flex min-w-0 flex-1 flex-col">
        <ViewerPanel node={node} state={shared.state} copy={copy} />
      </div>
    </div>
  );
}

function Strip({
  at,
  row,
  shown,
  last,
}: {
  at: SectionAt;
  row: number;
  shown: boolean;
  last?: boolean;
}) {
  if (!shown) {
    return null;
  }
  return (
    <div
      data-drop="row"
      data-key={`${at.tab}/${at.section}/${row}`}
      className={cn('absolute inset-x-0 z-[4] h-[14px]', last ? '-bottom-[7px]' : '-top-[7px]')}
    />
  );
}

function ArrangeRow({
  row,
  index,
  at,
  copy,
  shared,
  last,
}: {
  row: RowNode;
  index: number;
  at: SectionAt;
  copy: SectionNode['copy'];
  shared: Shared;
  last: boolean;
}) {
  // As the viewer does: a weight CSS cannot draw (not finite, or more than 10^6 times smaller than
  // the row's largest) leaves the row one column.
  const weights = row.cells.map(({ weight }) => weight);
  const largest = Math.max(...weights.filter((weight) => Number.isFinite(weight)), 0);
  const drawable = weights.every(
    (weight) => weight > 0 && Number.isFinite(weight) && largest / weight <= 1e6
  );
  const template = drawable
    ? row.cells.map(({ weight }) => `minmax(0,${weight}fr)`).join(' ')
    : undefined;
  const drop = shared.drag?.drop;
  const lineAt = (rowIndex: number) =>
    drop?.kind === 'row' &&
    drop.tab === at.tab &&
    drop.section === at.section &&
    drop.row === rowIndex;
  return (
    <div
      data-arrange-row={row.key}
      style={template ? ({ '--viewer-columns': template } as CSSProperties) : undefined}
      className="border-hair relative grid grid-cols-1 border-t md:[grid-template-columns:var(--viewer-columns)]"
    >
      <Strip at={at} row={index} shown={shared.drag !== null} />
      {last ? <Strip at={at} row={index + 1} shown={shared.drag !== null} last /> : null}
      {lineAt(index) ? (
        <span
          aria-hidden="true"
          className="bg-ink absolute inset-x-0 -top-px z-[4] h-[3px] rounded-[2px]"
        />
      ) : null}
      {last && lineAt(index + 1) ? (
        <span
          aria-hidden="true"
          className="bg-ink absolute inset-x-0 -bottom-0.5 z-[4] h-[3px] rounded-[2px]"
        />
      ) : null}
      {row.cells.map((cell, cellIndex) => (
        <div
          key={cell.key}
          data-cell={cell.key}
          className={cn(
            'relative flex min-w-0 flex-col',
            cellIndex > 0 && 'border-hair border-t md:border-l md:border-t-0'
          )}
        >
          {cellIndex > 0 ? (
            <span
              role="separator"
              aria-orientation="vertical"
              aria-label="Width"
              title="Drag to resize"
              onPointerDown={(event) => shared.startResize({ ...at, row: index }, cellIndex, event)}
              className="absolute inset-y-0 -left-[7px] z-[5] hidden w-[13px] cursor-col-resize touch-none md:block"
            >
              <span className="bg-ink absolute left-1 top-1/2 h-7 w-[5px] -translate-y-1/2 rounded-[3px] opacity-40" />
            </span>
          ) : null}
          {cell.panels.map((node, panelIndex) => (
            <ArrangePanel
              key={node.key}
              node={node}
              copy={copy}
              shared={shared}
              stackedBelow={panelIndex > 0}
            />
          ))}
        </div>
      ))}
    </div>
  );
}

function ArrangeSection({
  section,
  at,
  count,
  copy,
  shared,
}: {
  section: SectionNode;
  at: SectionAt;
  count: number;
  copy: SectionNode['copy'];
  shared: Shared;
}) {
  const { document, update } = shared;
  const titled = section.title !== null;
  const empty = section.rows.length === 0;
  const removable = removeSection(document, at) !== document;
  const name = section.title ?? '';
  const nameField = useRef<HTMLInputElement>(null);
  // A section just added takes the cursor in its name, ready to be typed over.
  useLayoutEffect(() => {
    if (nameField.current && shared.focusName(`section:${at.tab}/${at.section}`)) {
      nameField.current.focus();
      nameField.current.select();
    }
  });
  const dropHere =
    shared.drag?.drop?.kind === 'row' &&
    shared.drag.drop.tab === at.tab &&
    shared.drag.drop.section === at.section;
  return (
    <section
      data-section={section.key}
      aria-label={titled ? name || 'Section' : undefined}
      className={cn(titled && 'border-edge border-t')}
    >
      {titled ? (
        <div className="flex flex-wrap items-center gap-2 px-5 pb-2.5 pt-4">
          <input
            ref={nameField}
            type="text"
            aria-label="Section name"
            value={name}
            maxLength={160}
            onChange={(event) => update((d) => renameSection(d, at, event.target.value))}
            className={cn(
              'border-edge text-ink h-8 min-w-0 flex-[0_1_260px] rounded-[6px] border bg-transparent px-2 text-[16px] font-medium md:h-[26px] md:text-[13px]',
              focusRing
            )}
          />
          {section.repeat ? (
            <span className="border-edge text-ink-mid inline-flex h-5 items-center rounded-full border px-2 text-[11px]">
              Repeats per {section.repeat.variable}
            </span>
          ) : null}
          <span className="ml-auto flex items-center gap-0.5">
            <Tool
              label="↑"
              title="Move this section up"
              onClick={() => update((d) => moveSection(d, at, -1))}
              disabled={at.section === 0}
            />
            <Tool
              label="↓"
              title="Move this section down"
              onClick={() => update((d) => moveSection(d, at, 1))}
              disabled={at.section >= count - 1}
            />
            <MoreMenu
              variant="row"
              label={`${name || 'Section'}: section options`}
              className="ml-1"
            >
              <DropdownMenuRadioGroup
                aria-label="When the dashboard opens"
                value={section.collapsed ? 'collapsed' : 'open'}
                onValueChange={(value) =>
                  update((d) => setSectionCollapsed(d, at, value === 'collapsed'))
                }
              >
                <DropdownMenuRadioItem value="open" className="text-[12px]">
                  Default open
                </DropdownMenuRadioItem>
                <DropdownMenuRadioItem value="collapsed" className="text-[12px]">
                  Default collapsed
                </DropdownMenuRadioItem>
              </DropdownMenuRadioGroup>
              {removable ? (
                <>
                  <MoreMenuSeparator />
                  <MoreMenuItem onSelect={() => update((d) => removeSection(d, at))}>
                    Remove section
                  </MoreMenuItem>
                </>
              ) : null}
            </MoreMenu>
          </span>
        </div>
      ) : null}
      {empty ? (
        <div
          data-drop="row"
          data-key={`${at.tab}/${at.section}/0`}
          className={cn(
            'text-ink-mid mx-5 mb-2 flex h-24 items-center justify-center rounded-[6px] border border-dashed text-[11px]',
            dropHere ? 'border-ink' : 'border-edge'
          )}
        >
          No panels
        </div>
      ) : (
        section.rows.map((row, index) => (
          <ArrangeRow
            key={row.key}
            row={row}
            index={index}
            at={at}
            copy={copy}
            shared={shared}
            last={index === section.rows.length - 1}
          />
        ))
      )}
      {section.repeat ? null : (
        <div className="px-5 pb-3.5 pt-2.5">
          <AddPanelMenu
            onExplore={() => shared.addPanel(at)}
            onSlo={(panel) => shared.update((document) => addPanelOnly(document, panel, at))}
          />
        </div>
      )}
    </section>
  );
}

/**
 * "Add panel" under a section: the ways to make a panel. An SLO panel is chosen here; a
 * chart comes from Explore, with this dashboard and section as its target.
 */
function AddPanelMenu({
  onExplore,
  onSlo,
}: {
  onExplore: () => void;
  onSlo: (panel: SloPanel) => void;
}) {
  const [sloOpen, setSloOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  return (
    <>
      <DropdownMenu modal={false}>
        <DropdownMenuTrigger
          ref={trigger}
          className={cn(
            dashedButton,
            'data-[state=open]:bg-fill-selected h-[26px] px-2.5 text-[11px]'
          )}
        >
          Add panel
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="start"
          sideOffset={4}
          aria-label="Add a panel"
          className={cn(raisedSurface, 'min-w-[190px] rounded-[8px] p-1')}
        >
          <MoreMenuItem onSelect={() => setSloOpen(true)}>SLO panel</MoreMenuItem>
          <MoreMenuItem onSelect={onExplore}>Chart from Explore</MoreMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      <SloPanelDialog
        open={sloOpen}
        onOpenChange={setSloOpen}
        returnFocus={trigger}
        onAdd={(panel) => {
          onSlo(panel);
          setSloOpen(false);
        }}
      />
    </>
  );
}

/** A repeated section: its first copy is arranged, the others follow it, dimmed. */
function RepeatCopies({
  section,
  values,
  at,
  count,
  shared,
}: {
  section: SectionNode;
  values: readonly Scalar[];
  at: SectionAt;
  count: number;
  shared: Shared;
}) {
  const [first, ...rest] = values.length > 0 ? expandRepeat(section, values) : [section];
  return (
    <>
      <ArrangeSection section={section} at={at} count={count} copy={first.copy} shared={shared} />
      {rest.length > 0 ? (
        <div inert data-repeat-copies className="opacity-50">
          {rest.map((copy) => (
            <ViewerSection key={copy.key} section={copy} state={shared.state} />
          ))}
        </div>
      ) : null}
    </>
  );
}

function RepeatFromTop(props: {
  section: SectionNode;
  variable: Variable;
  at: SectionAt;
  count: number;
  shared: Shared;
}) {
  const { view, document } = props.shared.state;
  const source = pickerSource(document.queries, props.variable.name);
  const { values } = usePickerValues(view.scope, props.variable, source, view.time);
  const top =
    values === undefined ? undefined : pickerOptions(props.variable, source.signal, values, 'all');
  const list = repeatValues('all', top, props.section.repeat?.max ?? 1) ?? [];
  return <RepeatCopies {...props} values={list} />;
}

function ArrangeAnySection(props: {
  section: SectionNode;
  at: SectionAt;
  count: number;
  shared: Shared;
}) {
  const { section, shared } = props;
  if (!section.repeat) {
    return <ArrangeSection {...props} copy={undefined} />;
  }
  const { view, document } = shared.state;
  const variable = repeatVariable(document.variables, section.repeat);
  const index = variable ? view.variables.indexOf(variable) : -1;
  const choice = index >= 0 ? view.choices[index].value : undefined;
  if (variable && choice === 'all') {
    return <RepeatFromTop {...props} variable={variable} />;
  }
  const values =
    choice === undefined ? [] : (repeatValues(choice, undefined, section.repeat.max) ?? []);
  return <RepeatCopies {...props} values={values} />;
}

/** Leaving with an arrangement not saved asks first: links in the page and closing the window. */
function useLeaveGuard(active: boolean, ask: (to: string) => void) {
  useEffect(() => {
    if (!active) {
      return;
    }
    const unload = (event: BeforeUnloadEvent) => event.preventDefault();
    const click = (event: MouseEvent) => {
      if (event.defaultPrevented || event.button !== 0) {
        return;
      }
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }
      const anchor = (event.target as Element | null)?.closest?.('a[href]');
      if (!(anchor instanceof HTMLAnchorElement) || anchor.target === '_blank') {
        return;
      }
      const url = new URL(anchor.href, window.location.href);
      if (url.origin !== window.location.origin) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      ask(url.pathname + url.search + url.hash);
    };
    window.addEventListener('beforeunload', unload);
    window.document.addEventListener('click', click, true);
    return () => {
      window.removeEventListener('beforeunload', unload);
      window.document.removeEventListener('click', click, true);
    };
  }, [active, ask]);
}

export type ArrangePageProps = {
  arrange: Arrange & { draft: NonNullable<Arrange['draft']> };
  dashboardId: string;
  read: DashboardActionRequest;
  search: URLSearchParams;
  header: { title: string; back?: PageBack; mark?: ReactNode };
  /** Where Add panel goes for a section: Explore, with this dashboard as the target. */
  addPanelHref: (at: SectionAt) => string;
};

/**
 * A dashboard being arranged: every section open, Cancel and Save layout in place of
 * the variables, tabs and section names edited in place, and each panel moved by its grip or by
 * the buttons on the selected panel. Panels keep reading as they do on the page.
 */
export function ArrangePage({
  arrange,
  dashboardId,
  read,
  search,
  header,
  addPanelHref,
}: ArrangePageProps) {
  const navigate = useNavigate();
  const { draft, update } = arrange;
  const { document } = draft;
  const view = useDashboardView({
    dashboard: draft.base,
    dashboardId,
    read,
    search,
    showCurrentMonitorEvidence: true,
  });
  const tabs = layoutTabs(document);
  const open = Math.min(draft.tab, tabs.length - 1);
  const tab = tabs[open];
  const hasTabs = document.tabs !== undefined;
  const [selected, setSelected] = useState<string | null>(
    () => tab.sections[0]?.rows[0]?.cells[0]?.panels[0]?.id ?? null
  );
  const refocus = useRef<{ id: string; tool: string | null } | null>(null);
  const nameFocus = useRef<string | null>(null);
  const tabField = useRef<HTMLInputElement>(null);
  // A tab just added takes the cursor in its name.
  useLayoutEffect(() => {
    if (tabField.current && nameFocus.current === `tab:${open}`) {
      nameFocus.current = null;
      tabField.current.focus();
      tabField.current.select();
    }
  });
  const [drag, setDrag] = useState<Shared['drag']>(null);
  const [leaving, setLeaving] = useState<string | null>(null);
  const [ask] = useState(() => (to: string) => setLeaving(to));
  useLeaveGuard(arrange.dirty, ask);

  const state: ViewerLayoutState = {
    document,
    view,
    collapsed: () => false,
    toggle: () => undefined,
    openFullScreen: () => undefined,
  };

  function follow(move: (event: PointerEvent) => void, done?: () => void, cancelled?: () => void) {
    const stop = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', finish);
      window.removeEventListener('pointercancel', cancel);
    };
    const finish = () => {
      stop();
      done?.();
    };
    const cancel = () => {
      stop();
      cancelled?.();
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', finish);
    window.addEventListener('pointercancel', cancel);
  }

  const shared: Shared = {
    document,
    update,
    selected,
    select: setSelected,
    drag,
    state,
    openTab: arrange.setTab,
    refocusLater: (id, tool) => {
      refocus.current = { id, tool };
    },
    refocusNow: (id) => {
      const want = refocus.current;
      if (want?.id !== id) {
        return null;
      }
      refocus.current = null;
      return want;
    },
    focusName: (key) => {
      if (nameFocus.current !== key) {
        return false;
      }
      nameFocus.current = null;
      return true;
    },
    addPanel: (at) => {
      const to = addPanelHref(at);
      if (arrange.dirty) {
        setLeaving(to);
      } else {
        arrange.cancel();
        void navigate(to);
      }
    },
    startDrag: (id, event) => {
      if (event.button !== 0) {
        return;
      }
      event.preventDefault();
      setSelected(id);
      let drop: Drop | null = null;
      let last = 'null';
      setDrag({ id, drop: null });
      follow(
        (move) => {
          const hit = window.document
            .elementFromPoint(move.clientX, move.clientY)
            ?.closest('[data-drop]');
          let next: Drop | null = null;
          const key = hit?.getAttribute('data-key') ?? '';
          if (hit?.getAttribute('data-drop') === 'row') {
            const [t, s, r] = key.split('/').map(Number);
            next = { kind: 'row', tab: t, section: s, row: r };
          } else if (hit?.getAttribute('data-drop') === 'panel' && key !== id) {
            const box = hit.getBoundingClientRect();
            const fx = (move.clientX - box.left) / Math.max(1, box.width);
            const fy = (move.clientY - box.top) / Math.max(1, box.height);
            next =
              fy > 0.7
                ? { kind: 'below', target: key }
                : { kind: 'beside', target: key, side: fx < 0.5 ? 'left' : 'right' };
          }
          const text = JSON.stringify(next);
          if (text !== last) {
            last = text;
            drop = next;
            setDrag({ id, drop: next });
          }
        },
        () => {
          setDrag(null);
          const landed = drop;
          if (landed) {
            update((d) => dropPanel(d, id, landed));
          }
        },
        () => setDrag(null)
      );
    },
    startResize: (at, cell, event) => {
      if (event.button !== 0) {
        return;
      }
      event.preventDefault();
      const row = event.currentTarget.closest('[data-arrange-row]');
      const step = Math.max(1, row?.getBoundingClientRect().width ?? 1) / 12;
      const x0 = event.clientX;
      const start = document;
      follow((move) => update(() => resizeBetween(start, at, cell, (move.clientX - x0) / step)));
    },
    startHeight: (id, event) => {
      if (event.button !== 0) {
        return;
      }
      event.preventDefault();
      setSelected(id);
      const start = document;
      const units = heightUnits(start.panels[id]?.height);
      const y0 = event.clientY;
      follow((move) =>
        update(() =>
          setPanelHeight(start, id, units + Math.round((move.clientY - y0) / HEIGHT_STEP_PX))
        )
      );
    },
  };

  const tabBar = (
    <div role="tablist" aria-label="Dashboard tabs" className="flex flex-wrap items-center gap-1">
      {hasTabs
        ? tabs.map((item, index) =>
            index === open ? (
              <span key={item.key} className="inline-flex items-center gap-0.5">
                <input
                  ref={tabField}
                  type="text"
                  aria-label="Tab name"
                  value={item.title}
                  maxLength={80}
                  onChange={(event) => update((d) => renameTab(d, index, event.target.value))}
                  className={cn(
                    'border-edge text-ink h-8 w-[150px] rounded-[6px] border bg-transparent px-2 text-[16px] font-medium md:text-[12px]',
                    focusRing
                  )}
                />
                <Tool
                  label="←"
                  title="Move this tab left"
                  onClick={() => {
                    update((d) => moveTab(d, index, -1));
                    arrange.setTab(index - 1);
                  }}
                  disabled={index === 0}
                />
                <Tool
                  label="→"
                  title="Move this tab right"
                  onClick={() => {
                    update((d) => moveTab(d, index, 1));
                    arrange.setTab(index + 1);
                  }}
                  disabled={index === tabs.length - 1}
                />
              </span>
            ) : (
              <button
                key={item.key}
                type="button"
                role="tab"
                aria-selected={false}
                onClick={() => arrange.setTab(index)}
                className={cn(
                  'text-ink-mid hover:bg-fill-hover hover:text-ink inline-flex h-8 cursor-pointer items-center rounded-[6px] border-0 bg-transparent px-3 text-[12px]',
                  focusRing
                )}
              >
                {item.title}
              </button>
            )
          )
        : null}
      <button
        type="button"
        className={cn(dashedButton, 'ml-1')}
        disabled={addTab(document) === document}
        onClick={() => {
          const added = hasTabs ? tabs.length : 1;
          update(addTab);
          arrange.setTab(added);
          nameFocus.current = `tab:${added}`;
        }}
      >
        Add tab
      </button>
      {hasTabs && removeTab(document, open) !== document ? (
        <button
          type="button"
          className={quietButton}
          onClick={() => {
            update((d) => removeTab(d, open));
            arrange.setTab(Math.max(0, open - 1));
          }}
        >
          Remove this tab
        </button>
      ) : null}
    </div>
  );

  const controls = (
    <>
      <button
        type="button"
        className={quietButton}
        onClick={arrange.cancel}
        disabled={arrange.saving}
      >
        Cancel
      </button>
      <button
        type="button"
        className={outlinedButton}
        onClick={() => void arrange.save()}
        disabled={arrange.saving}
      >
        {arrange.saving ? 'Saving…' : 'Save layout'}
      </button>
    </>
  );

  return (
    <div data-arranging="">
      <PageHeader {...header} tabs={tabBar} controls={controls} />
      {arrange.notice ? (
        <div role="alert" className={noteClass}>
          <span className="text-status">{arrange.notice.text}</span>
          {arrange.notice.reload ? (
            <button
              type="button"
              onClick={() => void arrange.reload()}
              className={cn(
                'text-ink cursor-pointer border-0 bg-transparent p-0 text-[11px] underline underline-offset-2',
                focusRing
              )}
            >
              Reload
            </button>
          ) : null}
        </div>
      ) : null}
      <div
        role={hasTabs ? 'tabpanel' : undefined}
        aria-label={hasTabs ? tab.title : undefined}
        className="md:-mx-5"
      >
        {tab.sections.map((section, index) => (
          <ArrangeAnySection
            key={section.key}
            section={section}
            at={{ tab: open, section: index }}
            count={tab.sections.length}
            shared={shared}
          />
        ))}
        <div className="border-edge border-t px-5 pb-[18px] pt-3.5">
          <button
            type="button"
            className={dashedButton}
            disabled={addSection(document, open) === document}
            onClick={() => {
              const next = addSection(document, open);
              update(() => next);
              nameFocus.current = `section:${open}/${layoutTabs(next)[open].sections.length - 1}`;
            }}
          >
            Add section
          </button>
        </div>
      </div>
      <AlertDialog open={leaving !== null} onOpenChange={(next) => !next && setLeaving(null)}>
        <AlertDialogContent className="sm:max-w-sm">
          <AlertDialogHeader>
            <AlertDialogTitle>Leave without saving the layout?</AlertDialogTitle>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Stay</AlertDialogCancel>
            <button
              type="button"
              className={outlinedButton}
              onClick={() => {
                const to = leaving;
                setLeaving(null);
                arrange.cancel();
                if (to) {
                  void navigate(to);
                }
              }}
            >
              Leave
            </button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}
