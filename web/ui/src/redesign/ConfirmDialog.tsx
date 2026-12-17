import { useId, useLayoutEffect, useRef, type ReactNode, type RefObject } from 'react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from './dialog';
import { cn } from '../cn';
import { focusRing } from './classes';

/** One fact row: a muted label and its value ("Closes", "3 firings"). */
export type ConfirmFact = { label: string; value: ReactNode };

export type ConfirmDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Few words: "Resolve this firing", "Delete this monitor". */
  title: string;
  /** What it is about, on a muted line under the title: the monitor's name. */
  subject?: ReactNode;
  /** What will happen, as label and value rows. */
  facts?: readonly ConfirmFact[];
  /** An optional reason field, under the facts. Enter in it confirms. */
  reason?: {
    value: string;
    onChange: (value: string) => void;
    /** The field's label (default "Reason"). */
    label?: string;
    /** When true, Confirm waits for a reason. */
    required?: boolean;
  };
  /** The button's words: "Resolve", "Delete". */
  confirmLabel: string;
  cancelLabel?: string;
  /** Draws the confirm button in the status red, for what cannot be undone. */
  destructive?: boolean;
  /**
   * Runs on Confirm. The dialog stays open: close it with `onOpenChange(false)` once the action
   * succeeds, so a failure can show `error` in place.
   */
  onConfirm: () => void;
  /** While the action runs: Confirm is disabled. */
  pending?: boolean;
  /** Why the last attempt failed, in the status red above the buttons. */
  error?: ReactNode;
  children?: ReactNode;
  /**
   * Where focus goes on close when the control that opened the dialog is gone, for example a
   * deleted row's menu: the list, or its heading.
   */
  returnFocus?: RefObject<HTMLElement | null>;
};

/**
 * The centred dialog that confirms one action:
 * a title, the subject, fact rows, an optional reason, then Cancel and the action. A destructive
 * action is in the status red.
 */
export function ConfirmDialog({
  open,
  onOpenChange,
  title,
  subject,
  facts,
  reason,
  confirmLabel,
  cancelLabel = 'Cancel',
  destructive = false,
  onConfirm,
  pending = false,
  error,
  children,
  returnFocus,
}: ConfirmDialogProps) {
  const reasonId = useId();
  const reasonField = useRef<HTMLInputElement>(null);
  // The control that had focus when the dialog opened, to give focus back to on close: the dialog
  // has no trigger of its own. A layout effect runs before the dialog moves focus inside.
  const opener = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    if (open) {
      opener.current =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;
    }
  }, [open]);
  const blocked = pending || Boolean(reason?.required && !reason.value.trim());
  const confirm = () => {
    if (!blocked) {
      onConfirm();
    }
  };
  const rows = [...(facts ?? [])];

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        hideCloseButton
        onOpenAutoFocus={(event) => {
          if (reasonField.current) {
            event.preventDefault();
            reasonField.current.focus();
          }
        }}
        onCloseAutoFocus={(event) => {
          // Radix would focus a trigger this dialog does not have; give focus back ourselves.
          event.preventDefault();
          const target = opener.current?.isConnected ? opener.current : returnFocus?.current;
          target?.focus();
        }}
        className="bg-raised text-ink shadow-dialog border-edge block w-[440px] max-w-[calc(100%-32px)] gap-0 rounded-[8px] border p-5 text-[12px]"
      >
        <DialogTitle className="text-ink text-[13px] font-semibold leading-[1.35] tracking-normal">
          {title}
        </DialogTitle>
        {subject ? (
          <DialogDescription className="text-ink-mid pt-0.5 text-[12px]">
            {subject}
          </DialogDescription>
        ) : (
          <DialogDescription className="sr-only">{title}</DialogDescription>
        )}
        {rows.length || reason ? (
          <dl className="m-0 grid grid-cols-[96px_minmax(0,1fr)] items-baseline gap-x-3 gap-y-2 pt-3.5">
            {rows.map((fact) => (
              <div key={fact.label} className="contents">
                <dt className="text-ink-mid">{fact.label}</dt>
                <dd className="m-0 min-w-0">{fact.value}</dd>
              </div>
            ))}
            {reason ? (
              <div className="contents">
                <dt className="text-ink-mid self-center">
                  <label htmlFor={reasonId}>{reason.label ?? 'Reason'}</label>
                </dt>
                <dd className="m-0 min-w-0">
                  <input
                    ref={reasonField}
                    id={reasonId}
                    type="text"
                    value={reason.value}
                    required={reason.required}
                    onChange={(event) => reason.onChange(event.target.value)}
                    onKeyDown={(event) => {
                      // An Enter that ends an IME composition picks the text; it does not confirm.
                      if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                        event.preventDefault();
                        confirm();
                      }
                    }}
                    className={cn(
                      'border-edge text-ink h-8 w-full rounded-[6px] border bg-transparent px-2.5 text-[16px] md:text-[12px]',
                      focusRing
                    )}
                  />
                </dd>
              </div>
            ) : null}
          </dl>
        ) : null}
        {children ? <div className="pt-3.5">{children}</div> : null}
        {error ? (
          <p role="alert" className="text-status m-0 pt-3.5">
            {error}
          </p>
        ) : null}
        <div className="flex justify-end gap-2 pt-3.5">
          <button
            type="button"
            onClick={() => onOpenChange(false)}
            className={cn(
              'text-ink-mid hover:text-ink h-8 cursor-pointer rounded-[6px] border border-transparent bg-transparent px-3 text-[11px] transition-colors',
              focusRing
            )}
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            onClick={confirm}
            disabled={blocked}
            aria-busy={pending || undefined}
            className={cn(
              'h-8 cursor-pointer rounded-[6px] border bg-transparent px-3.5 text-[11px] font-medium transition-colors disabled:cursor-default disabled:opacity-50',
              destructive
                ? 'border-status text-status hover:bg-status-tint'
                : 'border-edge-control text-ink hover:bg-fill-hover',
              focusRing
            )}
          >
            {confirmLabel}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
