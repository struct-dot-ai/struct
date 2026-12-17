import { type RefObject, useId, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Link } from 'react-router-dom';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { ErrorState, LoadingState } from '../../redesign/states';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '../../redesign/dialog';
import { RadioGroup, RadioGroupItem } from '../../redesign/radio-group';
import type { SloPanel } from '../dashboard-v1';
import { RouteBuilder } from '../routes';
import { cn } from '../../cn';
import { useDashboards } from '../source';
import { sloPanelChoices, type SloPanelChoice } from './editor-slo-panel';

const field = cn(
  'border-edge-control text-ink h-8 w-full min-w-0 rounded-[6px] border bg-transparent px-2 text-[16px] disabled:opacity-50 md:text-[12px]',
  focusRing
);

function Choices({
  picked,
  onPick,
}: {
  picked: SloPanelChoice | null;
  onPick: (choice: SloPanelChoice) => void;
}) {
  const { read, scope, sloPages } = useDashboards();
  const list = useQuery({
    queryKey: ['dashboard-slos', scope],
    queryFn: ({ signal }) => read(signal, (request, api) => api.listSlos(undefined, request)),
    select: (response) => response.slos,
  });
  const ids = useId();
  if (list.isPending) {
    return <LoadingState size="panel" rows={3} label="Loading SLOs" />;
  }
  if (list.isError) {
    return (
      <ErrorState
        size="panel"
        error={list.error}
        title="Could not load SLOs"
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    );
  }
  const choices = sloPanelChoices(list.data);
  if (choices.length === 0) {
    return (
      <p className="text-ink-mid m-0 flex items-center gap-3 text-[12px]">
        No SLOs yet
        {sloPages ? (
          <Link to={RouteBuilder.SLO_NEW()} className={cn(outlinedButton, 'h-7')}>
            New SLO
          </Link>
        ) : null}
      </p>
    );
  }
  // Radix's radio group: arrow keys move between the choices and Tab leaves the group.
  return (
    <RadioGroup
      aria-label="Which SLOs this panel shows"
      value={picked?.key ?? ''}
      onValueChange={(key) => {
        const choice = choices.find((one) => one.key === key);
        if (choice) {
          onPick(choice);
        }
      }}
      className="border-edge max-h-64 gap-0 overflow-y-auto rounded-[6px] border p-1"
    >
      {choices.map((choice, index) => {
        const on = picked?.key === choice.key;
        const id = `${ids}-${index}`;
        return (
          <label
            key={choice.key}
            htmlFor={id}
            className={cn(
              'text-ink flex w-full min-w-0 cursor-pointer items-center gap-2 rounded-[4px] px-2 py-1.5 text-[12px]',
              on ? 'bg-fill-selected font-medium' : 'hover:bg-fill-hover'
            )}
          >
            <RadioGroupItem
              id={id}
              value={choice.key}
              aria-label={choice.sub ? `${choice.label}, ${choice.sub}` : choice.label}
            />
            <span className="min-w-0 truncate">{choice.label}</span>
            {choice.sub ? (
              <span className="text-ink-mid min-w-0 shrink-0 truncate text-[11px] font-normal">
                {choice.sub}
              </span>
            ) : null}
          </label>
        );
      })}
    </RadioGroup>
  );
}

/**
 * "SLO panel" from a section's Add panel: the panel shows one SLO, or
 * every SLO of a service, under a name. It is added to the arrangement being edited, and saved
 * with Save layout.
 */
export function SloPanelDialog({
  open,
  onOpenChange,
  onAdd,
  returnFocus,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onAdd: (panel: SloPanel) => void;
  returnFocus?: RefObject<HTMLElement | null>;
}) {
  const [picked, setPicked] = useState<SloPanelChoice | null>(null);
  const [name, setName] = useState('');
  const [named, setNamed] = useState(false);
  const title = (named ? name : (picked?.title ?? name)).trim();
  const reset = () => {
    setPicked(null);
    setName('');
    setNamed(false);
  };
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          reset();
        }
        onOpenChange(next);
      }}
    >
      <DialogContent
        className="sm:max-w-[420px]"
        onCloseAutoFocus={(event) => {
          if (returnFocus?.current) {
            event.preventDefault();
            returnFocus.current.focus();
          }
        }}
      >
        <DialogHeader>
          <DialogTitle>Add an SLO panel</DialogTitle>
          <DialogDescription className="sr-only">
            Choose one SLO, or every SLO of a service.
          </DialogDescription>
        </DialogHeader>
        <form
          className="flex flex-col gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (!picked || !title) {
              return;
            }
            onAdd({ ...picked.panel, title });
            reset();
          }}
        >
          <div className="text-ink-mid flex flex-col gap-1 text-[11px]">
            Shows
            <Choices picked={picked} onPick={setPicked} />
          </div>
          <label className="text-ink-mid flex flex-col gap-1 text-[11px]">
            Name
            <input
              className={field}
              value={named ? name : (picked?.title ?? name)}
              maxLength={160}
              onKeyDown={(event) => {
                // Enter that ends an IME composition picks the word; it does not add the panel.
                if (event.key === 'Enter' && event.nativeEvent.isComposing) {
                  event.preventDefault();
                }
              }}
              onChange={(event) => {
                setNamed(true);
                setName(event.target.value);
              }}
            />
          </label>
          <div className="flex justify-end gap-2">
            <button
              type="button"
              onClick={() => {
                // As Escape and the close button do: a dialog opened again starts empty.
                reset();
                onOpenChange(false);
              }}
              className={cn(outlinedButton, 'border-transparent')}
            >
              Cancel
            </button>
            <button type="submit" disabled={!picked || !title} className={outlinedButton}>
              Add panel
            </button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  );
}
