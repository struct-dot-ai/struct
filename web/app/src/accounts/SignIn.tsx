import { useState } from 'react';
import {
  AuthAlert,
  AuthCard,
  AuthField,
  AuthForm,
  AuthLayout,
  AuthSubmit,
  PasswordField,
} from 'struct-web-ui/auth';
import { ApiError } from '../api';
import type { Session } from '../session';
import { setUpFirstAdmin, signIn, type SessionAnswer } from './api';
import { problemText, startSession } from './problems';

/** Run one sign-in step: the busy flag, the problem to show, and the step itself. */
export function useSignInStep(
  onSignedIn: (session: Session) => void,
  describe: (error: unknown) => string = problemText
) {
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string>();
  const run = async (step: () => Promise<SessionAnswer>, missing?: string) => {
    if (busy) return;
    if (missing) {
      setProblem(missing);
      return;
    }
    setBusy(true);
    setProblem(undefined);
    try {
      onSignedIn(await startSession(await step()));
    } catch (error) {
      setBusy(false);
      setProblem(describe(error));
    }
  };
  return { busy, problem, run };
}

/** Sign-in with an email address and a password, styled as Struct Cloud's sign-in. */
export function SignInPage({ onSignedIn }: { onSignedIn: (session: Session) => void }) {
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const { busy, problem, run } = useSignInStep(onSignedIn);
  return (
    <AuthLayout>
      <AuthCard
        title="Sign in to Struct"
        subtitle="Welcome back! Please sign in to continue"
        footer="Don’t have an account? Ask an admin to invite you."
      >
        <AuthForm
          label="Sign in"
          onSubmit={() =>
            void run(
              () => signIn(email.trim(), password),
              !email.trim() || !password ? 'Enter your email address and password.' : undefined
            )
          }
        >
          <AuthField
            label="Email address"
            type="email"
            name="email"
            autoComplete="username"
            placeholder="Enter your email address"
            value={email}
            onChange={({ target: { value } }) => setEmail(value)}
          />
          <PasswordField
            name="password"
            autoComplete="current-password"
            placeholder="Enter your password"
            value={password}
            onChange={({ target: { value } }) => setPassword(value)}
            hint="Forgot it? An admin can make you a password reset link."
          />
          {problem ? <AuthAlert>{problem}</AuthAlert> : null}
          <AuthSubmit busy={busy}>Continue</AuthSubmit>
        </AuthForm>
      </AuthCard>
    </AuthLayout>
  );
}

/**
 * First-time setup, offered only while the server has no account: the administrator key makes the
 * first admin and signs them in. The key goes with that one request and is kept nowhere.
 */
export function SetupPage({ onSignedIn }: { onSignedIn: (session: Session) => void }) {
  const [key, setKey] = useState('');
  const [name, setName] = useState('');
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const { busy, problem, run } = useSignInStep(onSignedIn, (error) =>
    error instanceof ApiError && error.status === 401
      ? 'This key was not accepted. Check it and try again.'
      : problemText(error)
  );
  const missing =
    key.trim() && name.trim() && email.trim() && password ? undefined : 'Fill in every field.';
  return (
    <AuthLayout>
      <AuthCard
        title="Set up Struct"
        subtitle="Create the first admin account with the administrator key"
        footer="Struct writes the administrator key to its data volume at its first start."
      >
        <AuthForm
          label="Set up Struct"
          onSubmit={() =>
            void run(
              () =>
                setUpFirstAdmin(key.trim(), { name: name.trim(), email: email.trim(), password }),
              missing
            )
          }
        >
          <PasswordField
            label="Administrator key"
            name="struct-admin-key"
            autoComplete="off"
            spellCheck={false}
            placeholder="ak-…"
            value={key}
            onChange={({ target: { value } }) => setKey(value)}
            hint="Used for this step only. The page does not keep it."
          />
          <AuthField
            label="Your name"
            name="name"
            autoComplete="name"
            placeholder="Enter your name"
            value={name}
            onChange={({ target: { value } }) => setName(value)}
          />
          <AuthField
            label="Email address"
            type="email"
            name="email"
            autoComplete="username"
            placeholder="Enter your email address"
            value={email}
            onChange={({ target: { value } }) => setEmail(value)}
          />
          <PasswordField
            name="new-password"
            autoComplete="new-password"
            placeholder="Choose a password"
            value={password}
            onChange={({ target: { value } }) => setPassword(value)}
            hint="12 to 128 characters."
          />
          {problem ? <AuthAlert>{problem}</AuthAlert> : null}
          <AuthSubmit busy={busy}>Continue</AuthSubmit>
        </AuthForm>
      </AuthCard>
    </AuthLayout>
  );
}
