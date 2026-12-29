import { Loader2 } from 'lucide-react';
import { useState } from 'react';
import { toast } from 'sonner';
import { AuthAlert, PasswordField } from 'struct-web-ui/auth';
import { Button } from 'struct-web-ui/redesign/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from 'struct-web-ui/redesign/dialog';
import { SettingsCard } from 'struct-web-ui/settings';
import { changePassword } from '../accounts/api';
import { problemText } from '../accounts/problems';
import { ApiError } from '../api';
import { useSession } from '../session';

/**
 * Takes the cursor out of the field in use, and returns that field. React holds on to the last one,
 * with what was typed in it, so a dialog that went away around it would leave its passwords behind.
 */
function leaveField() {
  const field = document.activeElement;
  if (!(field instanceof HTMLElement)) return;
  field.blur();
  return field;
}

/**
 * Asks for the current password and the new one twice. They stay in this dialog and the one
 * request, and closing the dialog forgets them. The request is not a `useMutation`, whose cache
 * would keep both passwords for minutes after the dialog has closed.
 */
function PasswordDialog({ onClose }: { onClose: () => void }) {
  const { csrf, me, signal, signOut } = useSession();
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [again, setAgain] = useState('');
  const [problem, setProblem] = useState<string>();
  const [saving, setSaving] = useState(false);
  const close = () => {
    leaveField();
    onClose();
  };
  const save = async () => {
    const field = leaveField();
    setSaving(true);
    setProblem(undefined);
    try {
      await changePassword(csrf, current, next, signal);
      toast.success('Your password has been updated.');
      close();
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) {
        signOut();
        return;
      }
      setProblem(problemText(error));
      setSaving(false);
      if (!(document.activeElement instanceof HTMLInputElement)) field?.focus();
    }
  };
  const submit = () => {
    if (saving) return;
    if (!current || !next || !again) {
      setProblem('Fill in every field.');
    } else if (next !== again) {
      setProblem("Passwords don't match.");
    } else {
      void save();
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !saving) close();
      }}
    >
      <DialogContent className="sm:max-w-[420px]">
        <DialogHeader>
          <DialogTitle>Update password</DialogTitle>
          <DialogDescription>
            This signs you out everywhere else, in other browsers and the CLI.
          </DialogDescription>
        </DialogHeader>
        <form
          aria-label="Update password"
          noValidate
          onSubmit={(event) => {
            event.preventDefault();
            submit();
          }}
          className="flex flex-col gap-4"
        >
          <input
            type="text"
            name="email"
            autoComplete="username"
            value={me.user.email ?? ''}
            readOnly
            hidden
          />
          <PasswordField
            label="Current password"
            name="current-password"
            autoComplete="current-password"
            value={current}
            onChange={({ target: { value } }) => setCurrent(value)}
          />
          <PasswordField
            label="New password"
            name="new-password"
            autoComplete="new-password"
            value={next}
            onChange={({ target: { value } }) => setNext(value)}
            hint="12 to 128 characters."
          />
          <PasswordField
            label="Confirm password"
            name="confirm-password"
            autoComplete="new-password"
            value={again}
            onChange={({ target: { value } }) => setAgain(value)}
          />
          {problem ? <AuthAlert>{problem}</AuthAlert> : null}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={saving} onClick={close}>
              Cancel
            </Button>
            <Button type="submit" disabled={saving}>
              {saving ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
              Save
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/** Settings' Account tab: who is signed in, and their password. Everyone signed in has it. */
export function AccountTab() {
  const { me } = useSession();
  const [updating, setUpdating] = useState(false);
  return (
    <SettingsCard title="Your account" description="Manage your password.">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div className="min-w-0 text-[12px]">
          <p className="m-0 font-medium">{me.user.name || 'Your profile'}</p>
          {me.user.email ? (
            <p className="text-muted-foreground m-0 break-all">{me.user.email}</p>
          ) : null}
        </div>
        <Button variant="outline" onClick={() => setUpdating(true)}>
          Update password
        </Button>
      </div>
      {updating ? <PasswordDialog onClose={() => setUpdating(false)} /> : null}
    </SettingsCard>
  );
}
