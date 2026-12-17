import { useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Link } from 'react-router-dom';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { SidePanel } from '../../redesign/SidePanel';
import { Input } from '../../redesign/input';
import { cn } from '../../cn';
import { monitorHref } from '../shared/monitor-facts';
import {
  descriptionSave,
  DESTINATION_KIND_WORDS,
  destinationRows,
  draftDestination,
  followRead,
  MAX_GROUP_RECEIVERS,
  nameTaken,
  NO_FALLBACK_WORDS,
  remindWords,
  savedDescription,
  testOutcomes,
  withoutRow,
  type DestinationDraft,
  type DestinationRow,
} from './group-view';
import type { ComponentType } from 'react';
import type { AddDestinationProps } from './AddDestination';
import type { DeleteGroupDialogProps } from './DeleteGroupDialog';
import type {
  NotificationGroup,
  NotificationGroupDestination,
  NotificationGroupUpdate,
  NotificationGroupCreate,
  NotificationGroupTestDestinationResult,
  GroupMonitors,
} from './models';

export type GroupPanelSource = {
  useCreate: () => (data: NotificationGroupCreate) => Promise<NotificationGroup>;
  useUpdate: () => (
    id: string,
    data: NotificationGroupUpdate & { expectedUpdatedAt: string }
  ) => Promise<NotificationGroup>;
  useTest: () => {
    isPending: boolean;
    isSuccess: boolean;
    isError: boolean;
    error: unknown;
    results?: NotificationGroupTestDestinationResult[];
    send: (id: string, onSettled: () => void) => void;
  };
  useGroupMonitors: GroupMonitors;
  useSlackNames: (rows: readonly DestinationRow[]) => ReadonlyMap<string, string>;
  useNoFallbackPhones: (
    rows: readonly DestinationRow[],
    canConfigure: boolean
  ) => ReadonlySet<string>;
  AddDestination: ComponentType<AddDestinationProps>;
  DeleteGroupDialog: ComponentType<DeleteGroupDialogProps>;
  success: (message: string) => void;
  extractErrorMessage: (error: unknown, fallback: string) => string;
  errorCode: (error: unknown) => string | undefined;
};

const USERS_SHOWN = 6;
const smallButton = cn(outlinedButton, 'h-6 px-2.5 disabled:cursor-default disabled:opacity-50');
const fieldLabel = 'text-ink-mid w-[84px] shrink-0 pt-2 text-[11px]';

function clock(at: number): string {
  return new Date(at).toISOString().slice(11, 16);
}

function enterSaves(event: KeyboardEvent<HTMLInputElement>) {
  if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
    event.preventDefault();
    event.currentTarget.blur();
  }
}

function DestinationList({
  rows,
  names,
  outcomes,
  noPhone,
  canRemove,
  removeDisabled,
  onRemove,
}: {
  rows: readonly DestinationRow[];
  names: ReadonlyMap<string, string>;
  outcomes: ReadonlyMap<string, { ok: boolean; text: string }>;
  noPhone: ReadonlySet<string>;
  canRemove: boolean;
  removeDisabled: boolean;
  onRemove: (row: DestinationRow) => void;
}) {
  if (rows.length === 0) {
    return <p className="text-ink-mid m-0 py-2 text-[12px]">No destinations</p>;
  }
  const last = rows.length <= 1;
  return (
    <ul className="ph-no-capture m-0 list-none p-0">
      {rows.map((row) => {
        const outcome = outcomes.get(row.key);
        const where = names.get(row.receiver) ?? row.where;
        return (
          <li
            key={row.key}
            className="border-hair flex flex-col gap-0.5 border-t py-2 first:border-t-0"
          >
            <span className="flex min-w-0 items-baseline gap-2">
              <span title={where} className="text-ink min-w-0 truncate text-[12px] font-medium">
                {where}
              </span>
              <span className="text-ink-mid shrink-0 text-[11px]">
                {DESTINATION_KIND_WORDS[row.kind]}
              </span>
              <span className="flex-1" />
              {canRemove ? (
                <button
                  type="button"
                  disabled={removeDisabled || last}
                  aria-label={`Remove ${where}`}
                  title={last ? 'A group needs at least one destination' : undefined}
                  onClick={() => onRemove(row)}
                  className={cn(
                    'text-ink-mid hover:text-ink shrink-0 cursor-pointer rounded-[4px] border-0 bg-transparent px-1 text-[11px] disabled:cursor-default disabled:opacity-50',
                    focusRing
                  )}
                >
                  Remove
                </button>
              ) : null}
            </span>
            <span className="flex min-w-0 items-baseline gap-2 text-[11px]">
              {row.note ? <span className="text-ink-mid shrink-0">{row.note}</span> : null}
              {row.kind === 'imessage' && noPhone.has(row.receiver) ? (
                <span className="text-ink-mid shrink-0">{NO_FALLBACK_WORDS}</span>
              ) : null}
              {outcome ? (
                <span
                  className={cn('min-w-0 truncate', outcome.ok ? 'text-ink-mid' : 'text-status')}
                >
                  {outcome.text}
                </span>
              ) : null}
              <span className="text-ink-mid shrink-0">{remindWords(row.remindSeconds)}</span>
            </span>
          </li>
        );
      })}
    </ul>
  );
}

function UsedBy({
  groupId,
  useGroupMonitors,
}: {
  groupId: string;
  useGroupMonitors: GroupMonitors;
}) {
  const [all, setAll] = useState(false);
  const usage = useGroupMonitors(groupId);
  let content;
  if (usage.isPending) {
    content = <p className="text-ink-mid m-0 text-[12px]">Loading</p>;
  } else if (usage.isError || !usage.data) {
    content = (
      <p role="alert" className="text-ink m-0 flex items-center gap-3 text-[12px]">
        Could not load what uses it
        <button type="button" onClick={() => void usage.refetch()} className={smallButton}>
          Try again
        </button>
      </p>
    );
  } else if (usage.data.length === 0) {
    content = <p className="text-ink-mid m-0 text-[12px]">No monitors</p>;
  } else {
    const shown = all ? usage.data : usage.data.slice(0, USERS_SHOWN);
    content = (
      <div className="flex flex-col items-start gap-1">
        {shown.map((monitor) => (
          <Link
            key={monitor.id}
            to={monitorHref(monitor.id)}
            title={monitor.name}
            className={cn(
              'text-ink max-w-full truncate rounded-[4px] text-[12px] hover:underline',
              focusRing
            )}
          >
            {monitor.name}
          </Link>
        ))}
        {!all && usage.data.length > USERS_SHOWN ? (
          <button type="button" onClick={() => setAll(true)} className={cn(smallButton, 'mt-1')}>
            Show all {usage.data.length}
          </button>
        ) : null}
      </div>
    );
  }
  return (
    <section aria-label="Used by" className="border-hair border-t pt-3">
      <h3 className="text-ink m-0 mb-2 text-[12px] font-medium">Used by</h3>
      {content}
    </section>
  );
}

export type GroupPanelProps = {
  /** The group, or null for a new one. */
  group: NotificationGroup | null;
  groups: readonly NotificationGroup[];
  canConfigure: boolean;
  onClose: () => void;
  /** A saved change's answer: the group as it now is. */
  onSaved: (group: NotificationGroup) => void;
  onCreated: (group: NotificationGroup) => void;
  onDeleted: (groupId: string) => void;
  refresh: (monitorIds?: readonly string[]) => Promise<unknown>;
};

type PanelProps = GroupPanelProps & { source: GroupPanelSource };

export function GroupPanel({
  source,
  group,
  groups,
  canConfigure,
  onClose,
  onSaved,
  onCreated,
  onDeleted,
  refresh,
}: PanelProps) {
  return group ? (
    <SavedGroupPanel
      key={group.id}
      source={source}
      group={group}
      groups={groups}
      canConfigure={canConfigure}
      onClose={onClose}
      onSaved={onSaved}
      onDeleted={() => onDeleted(group.id)}
      refresh={refresh}
    />
  ) : (
    <NewGroupPanel
      source={source}
      groups={groups}
      onClose={onClose}
      onCreated={onCreated}
      refresh={refresh}
    />
  );
}

function SavedGroupPanel({
  source,
  group,
  groups,
  canConfigure,
  onClose,
  onSaved,
  onDeleted,
  refresh,
}: {
  source: GroupPanelSource;
  group: NotificationGroup;
  groups: readonly NotificationGroup[];
  canConfigure: boolean;
  onClose: () => void;
  onSaved: (group: NotificationGroup) => void;
  onDeleted: () => void;
  refresh: (monitorIds?: readonly string[]) => Promise<unknown>;
}) {
  const {
    useSlackNames,
    useNoFallbackPhones,
    AddDestination,
    DeleteGroupDialog,
    extractErrorMessage,
  } = source;
  const update = source.useUpdate();
  const test = source.useTest();
  const [busy, setBusy] = useState(false);
  const sending = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  // The description being typed, against the version it was started from; an untouched one
  // follows each new read of the group.
  const [draft, setDraft] = useState(() => savedDescription(group));
  const [readVersion, setReadVersion] = useState(group.updatedAt);
  if (readVersion !== group.updatedAt) {
    setReadVersion(group.updatedAt);
    setDraft((now) => followRead(now, group));
  }
  const [tested, setTested] = useState<{ at: number; updatedAt: string } | null>(null);
  const [deleting, setDeleting] = useState(false);
  const deleteButton = useRef<HTMLButtonElement>(null);
  const destinations = useMemo(() => group.destinations ?? [], [group.destinations]);
  const rows = useMemo(() => destinationRows(destinations), [destinations]);
  const names = useSlackNames(rows);
  const noPhone = useNoFallbackPhones(rows, canConfigure);
  const outcomes = useMemo(
    () => testOutcomes(rows, tested?.updatedAt === group.updatedAt ? (test.results ?? []) : []),
    [rows, tested, group.updatedAt, test.results]
  );

  /**
   * One write at a time (the description and Add and Remove are off while one is in flight),
   * against the given version. A saved answer is handed back at once, and the lists are read again
   * whether it worked or not, so a failed read cannot leave the next write on the version before.
   * Null when another write was in flight.
   */
  const write = async (
    data: NotificationGroupUpdate,
    expectedUpdatedAt: string
  ): Promise<{ ok: true; group: NotificationGroup } | { ok: false; error: unknown } | null> => {
    if (sending.current) {
      return null;
    }
    sending.current = true;
    setBusy(true);
    setError(null);
    try {
      const saved = await update(group.id, { ...data, expectedUpdatedAt });
      onSaved(saved);
      return { ok: true, group: saved };
    } catch (failure) {
      return { ok: false, error: failure };
    } finally {
      await refresh();
      sending.current = false;
      setBusy(false);
    }
  };

  const changeDestinations = async (next: NotificationGroupDestination[]): Promise<boolean> => {
    const answer = await write({ destinations: next }, group.updatedAt);
    if (answer && !answer.ok) {
      setError(extractErrorMessage(answer.error, 'Could not save the group'));
    }
    return Boolean(answer?.ok);
  };

  // Leaving the field or Enter (`leave`), or Save mine (`mine`); see `descriptionSave`.
  const saveDescription = async (how: 'leave' | 'mine') => {
    const step = descriptionSave(draft, group, how);
    if (step.kind === 'keep') {
      return;
    }
    if (step.kind === 'reset') {
      setDraft(savedDescription(group));
      return;
    }
    const answer = await write({ description: step.description }, step.expectedUpdatedAt);
    if (!answer) {
      return;
    }
    if (answer.ok) {
      setDraft(savedDescription(answer.group));
    } else if (source.errorCode(answer.error) === 'group_changed') {
      // Someone saved the group since this text was started: keep it, say so, and save it again
      // only when the person acts on it.
      setDraft((now) => ({ ...now, refused: now.text }));
    } else {
      setError(extractErrorMessage(answer.error, 'Could not save the description'));
    }
  };
  const add = async (destination: DestinationDraft) => {
    if (await changeDestinations([...destinations, draftDestination(destination)])) {
      setAdding(false);
    }
  };
  const sendTest = () => {
    if (test.isPending) {
      return;
    }
    const updatedAt = group.updatedAt;
    test.send(group.id, () => setTested({ at: Date.now(), updatedAt }));
  };

  return (
    <SidePanel title={group.name} label={`The group ${group.name}`} onClose={onClose}>
      <div className="flex flex-col gap-4">
        <div className="flex items-start gap-3">
          <span className={fieldLabel}>Description</span>
          {canConfigure ? (
            <Input
              aria-label="Group description"
              value={draft.text}
              maxLength={2000}
              disabled={busy}
              onChange={(event) => {
                const text = event.target.value;
                setDraft((now) => ({ ...now, text, dirty: true }));
              }}
              onBlur={() => void saveDescription('leave')}
              onKeyDown={enterSaves}
              className="h-8 min-w-0 flex-1 md:text-[12px]"
            />
          ) : (
            <span className="text-ink min-w-0 flex-1 pt-2 text-[12px]">
              {group.description || 'No description'}
            </span>
          )}
        </div>
        {draft.refused !== null ? (
          <div
            role="alert"
            className="text-ink-mid -mt-2 flex flex-wrap items-center gap-2 text-[11px]"
          >
            <span className="min-w-0">
              Someone saved this group since you started typing. It now reads “
              {group.description || 'nothing'}”.
            </span>
            <button
              type="button"
              disabled={busy}
              onClick={() => setDraft(savedDescription(group))}
              className={smallButton}
            >
              Keep theirs
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => void saveDescription('mine')}
              className={smallButton}
            >
              Save mine
            </button>
          </div>
        ) : null}
        <section aria-label="Destinations" className="border-hair border-t pt-3">
          <div className="mb-1 flex flex-wrap items-center gap-2">
            <h3 className="text-ink m-0 text-[12px] font-medium">Destinations</h3>
            <span className="flex-1" />
            {canConfigure && rows.length > 0 ? (
              <button
                type="button"
                disabled={test.isPending}
                aria-busy={test.isPending || undefined}
                onClick={sendTest}
                className={smallButton}
              >
                {tested ? 'Send test again' : 'Send test'}
              </button>
            ) : null}
            {canConfigure && !adding && rows.length < MAX_GROUP_RECEIVERS ? (
              <button
                type="button"
                disabled={busy}
                onClick={() => setAdding(true)}
                className={smallButton}
              >
                Add
              </button>
            ) : null}
          </div>
          <DestinationList
            rows={rows}
            names={names}
            outcomes={outcomes}
            noPhone={noPhone}
            canRemove={canConfigure}
            removeDisabled={busy}
            onRemove={(row) => void changeDestinations(withoutRow(destinations, row))}
          />
          {tested && test.isError ? (
            <p role="alert" className="text-status m-0 pt-1.5 text-[11px]">
              {extractErrorMessage(test.error, 'The test did not send')}
            </p>
          ) : null}
          {tested && test.isSuccess && tested.updatedAt === group.updatedAt ? (
            <p className="text-ink-mid m-0 pt-1.5 text-[11px]">
              Test sent {clock(tested.at)} UTC by you
            </p>
          ) : null}
          {adding ? (
            <AddDestination
              rows={rows}
              pending={busy}
              onAdd={(draft) => void add(draft)}
              onCancel={() => setAdding(false)}
            />
          ) : null}
        </section>
        {error ? (
          <p role="alert" className="text-status m-0 text-[12px]">
            {error}
          </p>
        ) : null}
        <UsedBy groupId={group.id} useGroupMonitors={source.useGroupMonitors} />
        {canConfigure ? (
          <div>
            <button
              ref={deleteButton}
              type="button"
              onClick={() => setDeleting(true)}
              className={cn(outlinedButton, 'h-7 px-3')}
            >
              Delete group
            </button>
          </div>
        ) : null}
      </div>
      {canConfigure ? (
        <DeleteGroupDialog
          group={group}
          groups={groups}
          open={deleting}
          onOpenChange={setDeleting}
          onDeleted={onDeleted}
          onChanged={refresh}
        />
      ) : null}
    </SidePanel>
  );
}

function NewGroupPanel({
  source,
  groups,
  onClose,
  onCreated,
  refresh,
}: {
  source: GroupPanelSource;
  groups: readonly NotificationGroup[];
  onClose: () => void;
  onCreated: (group: NotificationGroup) => void;
  refresh: (monitorIds?: readonly string[]) => Promise<unknown>;
}) {
  const { AddDestination, extractErrorMessage, useNoFallbackPhones } = source;
  const create = source.useCreate();
  const [creating, setCreating] = useState(false);
  const sending = useRef(false);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [destinations, setDestinations] = useState<NotificationGroupDestination[]>([]);
  const [labels, setLabels] = useState<ReadonlyMap<string, string>>(new Map());
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const rows = useMemo(() => destinationRows(destinations), [destinations]);
  const noPhone = useNoFallbackPhones(rows, true);
  const taken = nameTaken(groups, name);
  const ready = name.trim() !== '' && !taken && rows.length > 0 && !creating;

  const submit = async () => {
    if (!ready || sending.current) {
      return;
    }
    sending.current = true;
    setError(null);
    try {
      setCreating(true);
      const data = await create({
        name: name.trim(),
        description: description.trim() || null,
        destinations,
      });
      source.success(`Created ${data.name}`);
      onCreated(data);
    } catch (err) {
      setError(extractErrorMessage(err, 'Could not create the group'));
    } finally {
      sending.current = false;
      setCreating(false);
      await refresh();
    }
  };

  return (
    <SidePanel title="New group" label="A new group" onClose={onClose}>
      <div className="flex flex-col gap-4">
        <div className="flex items-start gap-3">
          <span className={fieldLabel}>Name</span>
          <span className="flex min-w-0 flex-1 flex-col gap-1">
            <Input
              aria-label="Group name"
              aria-invalid={taken || undefined}
              value={name}
              maxLength={255}
              onChange={(event) => setName(event.target.value)}
              className="h-8 md:text-[12px]"
            />
            {taken ? (
              <span className="text-status text-[11px]">
                A group named “{name.trim()}” already exists
              </span>
            ) : null}
          </span>
        </div>
        <div className="flex items-start gap-3">
          <span className={fieldLabel}>Description</span>
          <Input
            aria-label="Group description"
            value={description}
            maxLength={2000}
            onChange={(event) => setDescription(event.target.value)}
            className="h-8 min-w-0 flex-1 md:text-[12px]"
          />
        </div>
        <section aria-label="Destinations" className="border-hair border-t pt-3">
          <div className="mb-1 flex items-center gap-2">
            <h3 className="text-ink m-0 text-[12px] font-medium">Destinations</h3>
            <span className="flex-1" />
            {!adding && rows.length < MAX_GROUP_RECEIVERS ? (
              <button type="button" onClick={() => setAdding(true)} className={smallButton}>
                Add
              </button>
            ) : null}
          </div>
          <DestinationList
            rows={rows}
            names={labels}
            outcomes={new Map()}
            noPhone={noPhone}
            canRemove
            removeDisabled={creating}
            onRemove={(row) => setDestinations((now) => withoutRow(now, row))}
          />
          {adding ? (
            <AddDestination
              rows={rows}
              pending={false}
              onAdd={(draft) => {
                setDestinations((now) => [...now, draftDestination(draft)]);
                if (draft.label) {
                  setLabels((now) => new Map(now).set(draft.value.trim(), draft.label ?? ''));
                }
                setAdding(false);
              }}
              onCancel={() => setAdding(false)}
            />
          ) : null}
        </section>
        {error ? (
          <p role="alert" className="text-status m-0 text-[12px]">
            {error}
          </p>
        ) : null}
        <div className="flex justify-end gap-2">
          <button type="button" onClick={onClose} className={cn(outlinedButton, 'h-7 px-3')}>
            Cancel
          </button>
          <button
            type="button"
            disabled={!ready}
            aria-busy={creating || undefined}
            onClick={() => void submit()}
            className={cn(outlinedButton, 'h-7 px-3 disabled:cursor-default disabled:opacity-50')}
          >
            Create group
          </button>
        </div>
      </div>
    </SidePanel>
  );
}
