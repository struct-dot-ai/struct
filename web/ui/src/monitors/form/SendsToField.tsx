import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import type { GroupList } from './source';
import type { DispatchConfig } from './dispatchConfigs';
import { focusRing, menuItem, raisedSurface } from '../../redesign/classes';
import { DropdownMenu, DropdownMenuContent } from '../../redesign/dropdown-menu';
import { cn } from '../../cn';
import { channelWords } from './form-fields';
import { WasNote } from './FormControls';

const chip =
  'bg-fill-selected text-ink inline-flex h-7 min-w-0 max-w-full items-center gap-1 rounded-[6px] pl-2 pr-0.5 text-[12px]';

function RemoveButton({
  label,
  onClick,
  disabled,
}: {
  label: string;
  onClick: () => void;
  disabled?: boolean;
}) {
  if (disabled) {
    return null;
  }
  return (
    <button
      type="button"
      aria-label={label}
      title="Remove"
      onClick={onClick}
      className={cn(
        'text-ink-mid hover:text-ink hover:bg-fill-hover inline-flex size-6 flex-none cursor-pointer items-center justify-center rounded-[5px] border-0 bg-transparent p-0',
        focusRing
      )}
    >
      <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
        <path
          d="M3 3 L9 9 M9 3 L3 9"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.4"
          strokeLinecap="round"
        />
      </svg>
    </button>
  );
}

/**
 * Sends to: the monitor's notification groups as chips, and Add group. A channel
 * the monitor has of its own shows read-only and can be removed. With no group nobody is told,
 * and saving asks for one.
 */
export function SendsToField({
  groups,
  groupIds,
  onGroupIds,
  channels,
  onChannels,
  error,
  was,
  disabled,
}: {
  groups: GroupList;
  groupIds: readonly string[];
  onGroupIds: (next: string[]) => void;
  channels: readonly DispatchConfig[];
  onChannels: (next: DispatchConfig[]) => void;
  /** Why saving stopped, once the person tried to save without a group. */
  error: string | null;
  was: string;
  disabled: boolean;
}) {
  const byId = new Map((groups.data ?? []).map((group) => [group.id, group]));
  const others = (groups.data ?? []).filter((group) => !groupIds.includes(group.id));

  return (
    <>
      {groupIds.map((id) => {
        const group = byId.get(id);
        let name = group?.name;
        if (!name) {
          // A saved group is called missing only once the list has loaded.
          name = groups.isSuccess ? 'A group that no longer exists' : 'Group';
        }
        return (
          <span key={id} className={chip}>
            <span className="min-w-0 truncate">{name}</span>
            <RemoveButton
              label={`Remove ${name}`}
              disabled={disabled}
              onClick={() => onGroupIds(groupIds.filter((other) => other !== id))}
            />
          </span>
        );
      })}
      {channels.map((config) => (
        <span key={config.id} className={chip}>
          <span className="min-w-0 truncate">{channelWords(config)}</span>
          <RemoveButton
            label={`Remove ${channelWords(config).toLowerCase()}`}
            disabled={disabled}
            onClick={() => onChannels(channels.filter((other) => other.id !== config.id))}
          />
        </span>
      ))}
      {groupIds.length === 0 && channels.length === 0 ? (
        <span className="text-ink-mid">No group, so nobody is told</span>
      ) : null}
      {!disabled && groups.isSuccess && others.length > 0 ? (
        <DropdownMenu modal={false}>
          <DropdownMenuPrimitive.Trigger
            className={cn(
              'border-edge text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected inline-flex h-7 cursor-pointer items-center rounded-[6px] border border-dashed bg-transparent px-2 text-[12px]',
              focusRing
            )}
          >
            Add group
          </DropdownMenuPrimitive.Trigger>
          <DropdownMenuContent
            align="start"
            sideOffset={4}
            className={cn(
              raisedSurface,
              'max-h-[320px] min-w-[200px] overflow-y-auto rounded-[8px] p-1'
            )}
          >
            {others.map((group) => (
              <DropdownMenuPrimitive.Item
                key={group.id}
                className={menuItem}
                onSelect={() => onGroupIds([...groupIds, group.id])}
              >
                <span className="min-w-0 flex-1 truncate">{group.name}</span>
              </DropdownMenuPrimitive.Item>
            ))}
          </DropdownMenuContent>
        </DropdownMenu>
      ) : null}
      {groups.isPending ? <span className="text-ink-mid">Loading groups</span> : null}
      {groups.isError ? (
        <span role="alert" className="text-ink inline-flex items-center gap-2">
          Could not load groups
          <button
            type="button"
            onClick={() => void groups.refetch()}
            className={cn(
              'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 underline underline-offset-2',
              focusRing
            )}
          >
            Try again
          </button>
        </span>
      ) : null}
      <WasNote was={was} />
      {error ? (
        <p role="alert" className="text-status m-0 w-full text-[12px]">
          {error}
        </p>
      ) : null}
    </>
  );
}
