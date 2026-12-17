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
import type { Session } from '../session';
import { acceptLink } from './api';
import { clearLinkToken, readLinkToken, type LinkKind } from './linkToken';
import { useSignInStep } from './SignIn';

const WORDS = {
  join: {
    title: 'Join Struct',
    subtitle: 'Create your account to accept the invitation',
    button: 'Create account',
  },
  reset: {
    title: 'Reset your password',
    subtitle: 'Choose a new password to sign in with',
    button: 'Set password',
  },
};

/**
 * `/join` and `/reset-password`: the token from the link's fragment goes only to
 * `POST /api/auth/links/accept`, with the password chosen here, which signs the person in.
 */
export function LinkPage({
  kind,
  onSignedIn,
}: {
  kind: LinkKind;
  onSignedIn: (session: Session) => void;
}) {
  const [token] = useState(readLinkToken);
  const [name, setName] = useState('');
  const [password, setPassword] = useState('');
  const { busy, problem, run } = useSignInStep((session) => {
    clearLinkToken();
    onSignedIn(session);
  });
  const words = WORDS[kind];
  return (
    <AuthLayout>
      <AuthCard
        title={words.title}
        subtitle={words.subtitle}
        footer="A link works once and for 7 days. An admin can make you a new one."
      >
        {token ? (
          <AuthForm
            label={words.title}
            onSubmit={() =>
              void run(
                () => acceptLink(token, password, kind === 'join' ? name.trim() : undefined),
                kind === 'join' && !name.trim()
                  ? 'Enter your name and a password.'
                  : password
                    ? undefined
                    : 'Choose a password.'
              )
            }
          >
            {kind === 'join' ? (
              <AuthField
                label="Your name"
                name="name"
                autoComplete="name"
                placeholder="Enter your name"
                value={name}
                onChange={({ target: { value } }) => setName(value)}
              />
            ) : null}
            <PasswordField
              label={kind === 'join' ? 'Password' : 'New password'}
              name="new-password"
              autoComplete="new-password"
              placeholder="Choose a password"
              value={password}
              onChange={({ target: { value } }) => setPassword(value)}
              hint="12 to 128 characters."
            />
            {problem ? <AuthAlert>{problem}</AuthAlert> : null}
            <AuthSubmit busy={busy}>{words.button}</AuthSubmit>
          </AuthForm>
        ) : (
          <AuthAlert>
            This link is missing its token. Open the whole link again, or ask an admin for a new
            one.
          </AuthAlert>
        )}
      </AuthCard>
    </AuthLayout>
  );
}
