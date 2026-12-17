import { CheckCircle, Terminal, XCircle } from 'lucide-react';
import { useState, type ReactNode } from 'react';
import {
  AuthAlert,
  AuthButton,
  AuthField,
  AuthForm,
  AuthSubmit,
  StructWordmark,
} from 'struct-web-ui/auth';
import { ApiError } from '../api';
import { useSession } from '../session';
import { decideDeviceCode, verifyDeviceCode, type DeviceRequest } from './api';
import { clearDeviceCode, readDeviceCode } from './deviceCode';

// The server's user-code alphabet: 20 consonants, eight characters.
const CODE_CHARACTERS = /[^BCDFGHJKLMNPQRSTVWXZ]/g;

/** Uppercase, drop separators and anything outside the alphabet, show as XXXX-XXXX. */
function formatUserCode(value: string): string {
  const code = value.toUpperCase().replace(CODE_CHARACTERS, '').slice(0, 8);
  return code.length > 4 ? `${code.slice(0, 4)}-${code.slice(4)}` : code;
}

function errorMessage(error: unknown): string {
  if (error instanceof ApiError && error.status === 400) {
    return 'That code is not valid, has expired or was already used. Check the code in your terminal, or run struct login again.';
  }
  if (error instanceof ApiError && error.status === 429) {
    return 'Too many attempts. Wait a few minutes, then try again.';
  }
  return 'The code could not be checked. Try again.';
}

function Frame({ children }: { children: ReactNode }) {
  return (
    <div className="bg-shell text-ink flex min-h-screen w-full flex-col items-center justify-center px-4 py-10">
      <div className="flex w-full max-w-md flex-col gap-6">
        <StructWordmark className="text-ink h-7 w-auto self-center" />
        <div className="border-edge bg-sheet rounded-[10px] border shadow-sm">{children}</div>
      </div>
    </div>
  );
}

function Header({ title, children }: { title: string; children: ReactNode }) {
  return (
    <div className="flex flex-col items-center gap-3 px-6 pt-6 text-center">
      <div className="bg-shell flex size-12 items-center justify-center rounded-[8px]">
        <Terminal className="text-ink-mid size-6" aria-hidden />
      </div>
      <h1 className="m-0 text-[18px] font-medium">{title}</h1>
      <p className="text-ink-mid m-0 text-[13px]">{children}</p>
    </div>
  );
}

type Step =
  | { kind: 'enter' }
  | { kind: 'confirm'; request: DeviceRequest }
  | { kind: 'done'; approved: boolean };

/**
 * `/device`: the person types, or follows a link with, the code the Struct CLI shows. A valid code
 * shows what asked for it; the CLI signs in as this person only when they press Approve.
 */
export function DevicePage() {
  const { csrf, me, signal } = useSession();
  const [code, setCode] = useState(() => formatUserCode(readDeviceCode() ?? ''));
  const [step, setStep] = useState<Step>({ kind: 'enter' });
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string>();
  const who = me.user.name || me.user.email || 'you';

  const act = async (work: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setProblem(undefined);
    try {
      await work();
    } catch (error) {
      if (!signal.aborted) setProblem(errorMessage(error));
    } finally {
      setBusy(false);
    }
  };

  if (window.self !== window.top) {
    return <p role="alert">Open device login in a browser tab to continue.</p>;
  }

  if (step.kind === 'done') {
    return (
      <Frame>
        <div className="flex flex-col items-center gap-3 p-8 text-center">
          {step.approved ? (
            <CheckCircle className="size-10 text-green-600" aria-hidden />
          ) : (
            <XCircle className="text-ink-mid size-10" aria-hidden />
          )}
          <h1 className="m-0 text-[18px] font-medium">
            {step.approved ? 'Device approved' : 'Device login canceled'}
          </h1>
          <p className="text-ink-mid m-0 text-[13px]">
            {step.approved
              ? 'Device authorization is approved. Return to your terminal to finish signing in.'
              : 'Nothing was authorized. You can close this tab.'}
          </p>
        </div>
      </Frame>
    );
  }

  if (step.kind === 'confirm') {
    const decide = (approved: boolean) =>
      act(async () => {
        await decideDeviceCode(csrf, step.request.userCode, approved, signal);
        clearDeviceCode();
        setStep({ kind: 'done', approved });
      });
    return (
      <Frame>
        <Header title="Approve this device?">
          {step.request.deviceName || 'The Struct CLI'} asks to sign in to Struct as {who}. It will
          act with your role until you log out there.
        </Header>
        <div className="flex flex-col gap-4 p-6">
          <p className="bg-shell m-0 rounded-[6px] py-2 text-center font-mono text-[18px] tracking-widest">
            {step.request.userCode}
          </p>
          <p className="text-ink-mid m-0 text-[12px]">
            Check that it matches your terminal. Only approve a code you started yourself: Struct
            never asks for one by email or chat.
          </p>
          {problem ? <AuthAlert>{problem}</AuthAlert> : null}
          <div className="grid grid-cols-2 gap-3">
            <AuthButton disabled={busy} onClick={() => void decide(false)}>
              Deny
            </AuthButton>
            <AuthForm label="Approve" onSubmit={() => void decide(true)}>
              <AuthSubmit busy={busy}>Approve</AuthSubmit>
            </AuthForm>
          </div>
        </div>
      </Frame>
    );
  }

  const complete = code.replace('-', '').length === 8;
  return (
    <Frame>
      <Header title="Connect a device">
        Enter the code shown by <code>struct login --device</code> in your terminal.
      </Header>
      <div className="p-6">
        <AuthForm
          label="Enter the device code"
          onSubmit={() =>
            void act(async () => {
              if (!complete) return;
              setStep({ kind: 'confirm', request: await verifyDeviceCode(csrf, code, signal) });
            })
          }
        >
          <AuthField
            label="Device code"
            value={code}
            onChange={({ target: { value } }) => setCode(formatUserCode(value))}
            placeholder="XXXX-XXXX"
            autoComplete="off"
            autoCapitalize="characters"
            spellCheck={false}
            autoFocus
            className="text-center font-mono text-[18px] tracking-widest md:text-[18px]"
            dir="ltr"
            hint="Check that it matches your terminal. Only enter a code you started yourself: Struct never asks for one by email or chat."
          />
          {problem ? <AuthAlert>{problem}</AuthAlert> : null}
          <AuthSubmit busy={busy} disabled={!complete}>
            Continue
          </AuthSubmit>
        </AuthForm>
      </div>
    </Frame>
  );
}
