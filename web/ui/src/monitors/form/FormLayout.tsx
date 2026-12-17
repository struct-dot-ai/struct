import type { ReactNode } from 'react';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { ConfirmDialog } from '../../redesign/ConfirmDialog';
import { InfoMark } from '../../redesign/InfoMark';
import { PageHeader, type PageBack } from '../../redesign/PageHeader';
import { cn } from '../../cn';
import type { FieldReading } from './form-fields';

/**
 * The monitor form's page: a back link, the title with Cancel and
 * Create or Save, the fields at the left and the preview at the right (below them on a phone).
 * While a save is in flight every field is disabled, so nothing typed then is lost.
 */
export function FormLayout({
  title,
  back,
  readOnly,
  submitLabel,
  onSubmit,
  onCancel,
  saving,
  submitDisabled,
  error,
  stale = [],
  fields,
  preview,
  dialogs,
}: {
  title: string;
  back: PageBack;
  /** Why the form only shows the monitor. */
  readOnly: string | null;
  submitLabel: string;
  onSubmit: () => void;
  onCancel: () => void;
  saving: boolean;
  submitDisabled: boolean;
  /** Why the last save failed, or what it is waiting for. */
  error: string | null;
  /** Reads that failed to refresh: the form keeps what it showed, and says so. */
  stale?: ReadonlyArray<{ text: string; retry: () => void }>;
  fields: ReactNode;
  preview: ReactNode;
  dialogs?: ReactNode;
}) {
  return (
    <div className="flex w-full flex-col pb-12">
      <PageHeader
        title={title}
        back={back}
        mark={
          readOnly ? (
            <InfoMark label="Why this cannot be changed here" side="bottom">
              {readOnly}
            </InfoMark>
          ) : undefined
        }
        actions={
          readOnly ? undefined : (
            <>
              <button
                type="button"
                onClick={onCancel}
                disabled={saving}
                className={cn(
                  'text-ink-mid hover:text-ink inline-flex h-8 cursor-pointer items-center rounded-[6px] border border-transparent bg-transparent px-3 text-[11px] disabled:pointer-events-none disabled:opacity-50',
                  focusRing
                )}
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={onSubmit}
                disabled={saving || submitDisabled}
                aria-busy={saving}
                className={outlinedButton}
              >
                {saving ? `${submitLabel}…` : submitLabel}
              </button>
            </>
          )
        }
      />
      {error ? (
        <p role="alert" className="text-status m-0 mb-3 text-[12px]">
          {error}
        </p>
      ) : null}
      {stale.map((read) => (
        <p key={read.text} role="alert" className="text-ink-mid m-0 mb-3 text-[11px]">
          {read.text}{' '}
          <button type="button" onClick={read.retry} className="text-ink underline">
            Try again
          </button>
        </p>
      ))}
      <div className="grid min-w-0 gap-x-10 gap-y-8 lg:grid-cols-[minmax(0,1fr)_minmax(0,440px)]">
        <fieldset
          disabled={saving || readOnly !== null}
          className="m-0 min-w-0 border-0 p-0"
          aria-label="Monitor"
        >
          {fields}
        </fieldset>
        <section aria-label="Preview" className="min-w-0">
          {preview}
        </section>
      </div>
      {dialogs}
    </div>
  );
}

/** "Leave without saving?": each changed field as it was and as it is. */
export function LeaveDialog({
  open,
  onOpenChange,
  changes,
  onLeave,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  changes: readonly FieldReading[];
  onLeave: () => void;
}) {
  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title="Leave without saving?"
      facts={changes.map((change) => ({
        label: change.label,
        value: `${change.was} to ${change.now}`,
      }))}
      cancelLabel="Keep editing"
      confirmLabel="Discard changes"
      destructive
      onConfirm={onLeave}
    />
  );
}
