import { useState, type FormEvent } from 'react';
import { cn, focusRing } from 'struct-web-ui';
import { ApiError, NOT_STRUCT, readMe } from './api';
import type { Session } from './session';

function problemText(error: unknown) {
  if (error instanceof ApiError && (error.status === 401 || error.status === 403)) {
    return 'This key was not accepted. Check it and try again.';
  }
  if (error instanceof ApiError && error.code === NOT_STRUCT) {
    return 'The server at /api did not answer as a Struct server.';
  }
  return 'Could not reach the Struct server. Try again.';
}

/**
 * The sign-in page: a key for this Struct server, checked with `GET /api/me`. The key is held in
 * memory only, never in storage or a cookie.
 */
export function SignIn({ onSignedIn }: { onSignedIn: (session: Session) => void }) {
  const [key, setKey] = useState('');
  const [problem, setProblem] = useState<string>();
  const [checking, setChecking] = useState(false);

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const typed = key.trim();
    if (!typed || checking) {
      return;
    }
    setChecking(true);
    setProblem(undefined);
    try {
      const me = await readMe(typed);
      setKey('');
      onSignedIn({ key: typed, me });
    } catch (error) {
      setChecking(false);
      setProblem(problemText(error));
    }
  }

  return (
    <main className="bg-shell flex min-h-screen items-center justify-center p-6">
      <form
        onSubmit={(event) => void submit(event)}
        className="border-edge bg-sheet flex w-full max-w-[360px] flex-col gap-3 rounded-[10px] border p-6"
      >
        <h1 className="text-ink m-0 text-[20px] font-medium tracking-[-0.02em]">
          Sign in to Struct
        </h1>
        <p className="text-ink-mid m-0 text-[12px]">
          Use a key for this Struct server. It stays in this page’s memory: reloading or closing the
          page signs you out.
        </p>
        <label className="text-ink-mid flex flex-col gap-1 text-[11px]">
          Key
          <input
            type="password"
            name="struct-key"
            autoComplete="off"
            spellCheck={false}
            value={key}
            onChange={({ target: { value } }) => setKey(value)}
            className={cn(
              'border-edge-control text-ink h-8 rounded-[6px] border bg-transparent px-2.5 text-[16px] md:text-[12px]',
              focusRing
            )}
          />
        </label>
        {problem ? (
          <p role="alert" className="text-status m-0 text-[12px]">
            {problem}
          </p>
        ) : null}
        <button
          type="submit"
          disabled={checking || !key.trim()}
          className={cn(
            'bg-ink text-sheet h-8 cursor-pointer rounded-[6px] border-0 px-3 text-[12px] font-medium disabled:cursor-default disabled:opacity-50',
            focusRing
          )}
        >
          {checking ? 'Signing in…' : 'Sign in'}
        </button>
      </form>
    </main>
  );
}
