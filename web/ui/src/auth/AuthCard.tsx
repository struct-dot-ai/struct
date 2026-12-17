import { Eye, EyeOff, Loader2 } from 'lucide-react';
import { useId, useState, type InputHTMLAttributes, type ReactNode } from 'react';
import { cn } from '../cn';
import { StructIcon } from './StructLogo';

/**
 * The sign-in card, styled as Struct Cloud's: the icon, a title and a line under it, the form, and
 * a grey footer band.
 */
export function AuthCard({
  title,
  subtitle,
  children,
  footer,
}: {
  title: string;
  subtitle?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
}) {
  return (
    <div className="border-edge bg-sheet mx-auto w-full max-w-[400px] overflow-hidden rounded-[12px] border shadow-[0_5px_15px_0_rgba(0,0,0,0.08),0_15px_35px_-5px_rgba(25,28,33,0.2)]">
      <div className="flex flex-col gap-8 px-10 pb-12 pt-8">
        <div className="flex flex-col items-center gap-6 text-center">
          <StructIcon className="size-12" />
          <div className="flex flex-col gap-1">
            <h1 className="text-ink m-0 text-[17px] font-bold leading-[1.4]">{title}</h1>
            {subtitle ? (
              <p className="text-ink-mid m-0 text-[13px] leading-[1.4]">{subtitle}</p>
            ) : null}
          </div>
        </div>
        {children}
      </div>
      {footer ? (
        <div className="border-edge bg-shell text-ink-mid border-t px-10 py-4 text-center text-[13px]">
          {footer}
        </div>
      ) : null}
    </div>
  );
}

/** A form inside `AuthCard`: its fields 24 px apart. */
export function AuthForm({
  onSubmit,
  children,
  label,
}: {
  onSubmit: () => void;
  children: ReactNode;
  label?: string;
}) {
  return (
    <form
      aria-label={label}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        onSubmit();
      }}
      className="flex flex-col gap-6"
    >
      {children}
    </form>
  );
}

const inputClass =
  'border-edge-control text-ink placeholder:text-ink-faint h-8 w-full rounded-[6px] border bg-transparent px-3 text-[16px] shadow-[0_1px_1px_0_rgba(0,0,0,0.04)] outline-none focus-visible:border-ink-mid focus-visible:ring-[3px] focus-visible:ring-ink/10 md:text-[13px]';

/** A labelled field, as Cloud's sign-in shows one. */
export function AuthField({
  label,
  hint,
  className,
  ...input
}: { label: string; hint?: ReactNode } & InputHTMLAttributes<HTMLInputElement>) {
  const id = useId();
  return (
    <div className="flex flex-col gap-2">
      <label htmlFor={id} className="text-ink text-[13px] font-medium">
        {label}
      </label>
      <input id={id} {...input} className={cn(inputClass, className)} />
      {hint ? <p className="text-ink-mid m-0 text-[12px]">{hint}</p> : null}
    </div>
  );
}

/** A password field with Cloud's show and hide button. */
export function PasswordField({
  label = 'Password',
  hint,
  ...input
}: { label?: string; hint?: ReactNode } & Omit<InputHTMLAttributes<HTMLInputElement>, 'type'>) {
  const id = useId();
  const [shown, setShown] = useState(false);
  return (
    <div className="flex flex-col gap-2">
      <label htmlFor={id} className="text-ink text-[13px] font-medium">
        {label}
      </label>
      <div className="relative">
        <input
          id={id}
          {...input}
          type={shown ? 'text' : 'password'}
          className={cn(inputClass, 'pr-9')}
        />
        <button
          type="button"
          aria-label={shown ? 'Hide password' : 'Show password'}
          onClick={() => setShown((was) => !was)}
          className="text-ink-mid hover:text-ink absolute right-0 top-0 flex h-8 w-9 cursor-pointer items-center justify-center border-0 bg-transparent"
        >
          {shown ? <EyeOff size={16} aria-hidden /> : <Eye size={16} aria-hidden />}
        </button>
      </div>
      {hint ? <p className="text-ink-mid m-0 text-[12px]">{hint}</p> : null}
    </div>
  );
}

/** Cloud's primary button: dark, full width, with a small arrow. */
export function AuthSubmit({
  children,
  busy = false,
  disabled = false,
}: {
  children: ReactNode;
  busy?: boolean;
  disabled?: boolean;
}) {
  return (
    <button
      type="submit"
      disabled={busy || disabled}
      className="bg-ink text-sheet focus-visible:ring-ink/25 flex h-8 w-full cursor-pointer items-center justify-center gap-2 rounded-[6px] border-0 bg-gradient-to-b from-white/15 to-transparent text-[13px] font-medium shadow-[0_1px_1px_0_rgba(255,255,255,0.07)_inset,0_2px_3px_0_rgba(34,42,53,0.2),0_1px_1px_0_rgba(0,0,0,0.24)] focus-visible:outline-none focus-visible:ring-[3px] disabled:cursor-default disabled:opacity-60"
    >
      {busy ? <Loader2 size={14} className="animate-spin" aria-hidden /> : null}
      {children}
      {busy ? null : (
        <svg viewBox="0 0 16 16" aria-hidden className="size-2.5 opacity-60" fill="currentColor">
          <path d="M5 3.5v9l7-4.5z" />
        </svg>
      )}
    </button>
  );
}

/** A secondary button with Cloud's outline style. */
export function AuthButton({
  children,
  onClick,
  disabled = false,
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className="border-edge-control text-ink hover:bg-shell focus-visible:ring-ink/10 flex h-8 w-full cursor-pointer items-center justify-center gap-2 rounded-[6px] border bg-transparent text-[13px] font-medium shadow-[0_1px_1px_0_rgba(0,0,0,0.04)] focus-visible:outline-none focus-visible:ring-[3px] disabled:cursor-default disabled:opacity-60"
    >
      {children}
    </button>
  );
}

/** What went wrong, under the form's fields. */
export function AuthAlert({ children }: { children: ReactNode }) {
  return (
    <p
      role="alert"
      className="border-status/30 bg-status/5 text-status m-0 rounded-[6px] border px-3 py-2 text-[13px]"
    >
      {children}
    </p>
  );
}
