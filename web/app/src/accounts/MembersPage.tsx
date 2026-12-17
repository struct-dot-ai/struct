import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, UserPlus } from 'lucide-react';
import { useState, type ReactNode } from 'react';
import { ConfirmDialog } from 'struct-web-ui/redesign/ConfirmDialog';
import { PageHeader } from 'struct-web-ui/redesign/PageHeader';
import { outlinedButton } from 'struct-web-ui/redesign/classes';
import { copyText } from 'struct-web-ui/redesign/copyText';
import { ApiError, describeApiError } from '../api';
import { useSession } from '../session';
import { PageState } from '../states';
import {
  invite,
  makeResetLink,
  memberReads,
  removeMember,
  revokeInvitation,
  setRole,
  type Link,
  type Member,
} from './api';

const ROLES: Member['role'][] = ['member', 'admin'];
const ROLE_WORDS = { admin: 'Admin', member: 'Member' };

/** What a refused change says: the server's message for its own refusals. */
function refusal(error: unknown, fallback: string) {
  if (error instanceof ApiError && error.code && error.status < 500) return error.message;
  return describeApiError(error) ?? fallback;
}

function day(iso: string) {
  const date = new Date(iso);
  return Number.isNaN(date.getTime())
    ? ''
    : date.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
}

const field =
  'border-edge-control text-ink h-8 rounded-[6px] border bg-transparent px-2.5 text-[16px] md:text-[12px]';

/** A one-time link, shown once with a Copy button. */
function OneTimeLink({ link, what, onDone }: { link: Link; what: string; onDone: () => void }) {
  const [copied, setCopied] = useState(false);
  return (
    <div
      role="status"
      className="border-edge bg-shell flex flex-col gap-2 rounded-[8px] border p-4"
    >
      <p className="text-ink m-0 text-[12px] font-medium">
        {what} for {link.email}
      </p>
      <p className="text-ink-mid m-0 text-[12px]">
        Send this link to them. It works once, until {day(link.expiresAt)}, and is not shown again.
      </p>
      <div className="flex gap-2">
        <input
          readOnly
          aria-label="Link"
          value={link.url ?? ''}
          onFocus={({ target }) => target.select()}
          className={`${field} min-w-0 flex-1 font-mono`}
        />
        <button
          type="button"
          className={outlinedButton}
          onClick={() =>
            void copyText(link.url ?? '').then(
              () => setCopied(true),
              () => setCopied(false)
            )
          }
        >
          {copied ? <Check size={14} aria-hidden /> : <Copy size={14} aria-hidden />}
          {copied ? 'Copied' : 'Copy link'}
        </button>
        <button type="button" className={outlinedButton} onClick={onDone}>
          Done
        </button>
      </div>
    </div>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-2">
      <h2 className="text-ink m-0 text-[13px] font-medium">{title}</h2>
      <div className="border-edge overflow-hidden rounded-[8px] border text-[12px]">{children}</div>
    </section>
  );
}

const th = 'text-ink-mid px-4 py-[9px] text-left text-[11px] font-normal';
const td = 'border-hair border-t px-4 py-[11px]';

/**
 * `/members`: everyone with an account. An admin also invites people by link, changes roles,
 * makes password reset links, removes people and revokes invitations. Nobody changes their own
 * membership here.
 */
export function MembersPage() {
  const { csrf, me, signal } = useSession();
  const client = useQueryClient();
  const isAdmin = me.permission === 'admin';
  const members = useQuery({
    queryKey: ['members'],
    queryFn: ({ signal }) => memberReads.members(csrf, signal),
    staleTime: 30_000,
  });
  const invitations = useQuery({
    queryKey: ['invitations'],
    queryFn: ({ signal }) => memberReads.invitations(csrf, signal),
    enabled: isAdmin,
    staleTime: 30_000,
  });
  const [inviting, setInviting] = useState(false);
  const [email, setEmail] = useState('');
  const [role, setInviteRole] = useState<Member['role']>('member');
  const [shown, setShown] = useState<{ link: Link; what: string } | null>(null);
  const [problem, setProblem] = useState<string>();
  const [removing, setRemoving] = useState<Member | null>(null);

  const refresh = () =>
    Promise.all([
      client.invalidateQueries({ queryKey: ['members'] }),
      client.invalidateQueries({ queryKey: ['invitations'] }),
    ]);

  const change = useMutation({
    mutationFn: (work: () => Promise<unknown>) => work(),
    onMutate: () => setProblem(undefined),
    onError: (error) => setProblem(refusal(error, 'The change could not be saved.')),
    onSettled: () => void refresh(),
  });

  const sendInvite = () =>
    change.mutate(async () => {
      const link = await invite(csrf, email.trim(), role, signal);
      setShown({ link, what: 'Invitation' });
      setInviting(false);
      setEmail('');
      setInviteRole('member');
    });

  const pending = (invitations.data ?? []).filter((link) => link.status === 'pending');

  let list: ReactNode;
  if (members.isPending) {
    list = <PageState title="Loading members" busy />;
  } else if (members.isError) {
    list = (
      <PageState
        title="Members could not be read"
        detail={describeApiError(members.error)}
        action={
          <button type="button" className={outlinedButton} onClick={() => void members.refetch()}>
            Try again
          </button>
        }
      />
    );
  } else {
    list = (
      <table aria-label="Members" className="w-full table-fixed border-collapse">
        <thead>
          <tr>
            <th scope="col" className={th}>
              Person
            </th>
            <th scope="col" className={`${th} w-[120px]`}>
              Role
            </th>
            <th scope="col" className={`${th} hidden w-[120px] md:table-cell`}>
              Joined
            </th>
            {isAdmin ? (
              <th scope="col" className={`${th} w-[220px]`}>
                <span className="sr-only">Actions</span>
              </th>
            ) : null}
          </tr>
        </thead>
        <tbody>
          {members.data.map((member) => {
            const self = member.userId === me.user.id;
            return (
              <tr key={member.userId}>
                <td className={td}>
                  <span className="text-ink block truncate font-medium">
                    {member.name || member.email}
                    {self ? <span className="text-ink-mid font-normal"> (you)</span> : null}
                  </span>
                  {member.name ? (
                    <span className="text-ink-mid block truncate text-[11px]">{member.email}</span>
                  ) : null}
                </td>
                <td className={td}>
                  {isAdmin && !self ? (
                    <select
                      aria-label={`Role of ${member.email}`}
                      value={member.role}
                      disabled={change.isPending}
                      onChange={({ target: { value } }) =>
                        change.mutate(() =>
                          setRole(csrf, member.userId, value as Member['role'], signal)
                        )
                      }
                      className={field}
                    >
                      {ROLES.map((value) => (
                        <option key={value} value={value}>
                          {ROLE_WORDS[value]}
                        </option>
                      ))}
                    </select>
                  ) : (
                    <span className="text-ink">{ROLE_WORDS[member.role]}</span>
                  )}
                </td>
                <td className={`${td} text-ink-mid hidden text-[11px] md:table-cell`}>
                  {day(member.joinedAt)}
                </td>
                {isAdmin ? (
                  <td className={td}>
                    {self ? null : (
                      <span className="flex justify-end gap-1.5">
                        <button
                          type="button"
                          className={outlinedButton}
                          disabled={change.isPending}
                          onClick={() =>
                            change.mutate(async () =>
                              setShown({
                                link: await makeResetLink(csrf, member.userId, signal),
                                what: 'Password reset link',
                              })
                            )
                          }
                        >
                          Reset password
                        </button>
                        <button
                          type="button"
                          className={outlinedButton}
                          disabled={change.isPending}
                          onClick={() => setRemoving(member)}
                        >
                          Remove
                        </button>
                      </span>
                    )}
                  </td>
                ) : null}
              </tr>
            );
          })}
        </tbody>
      </table>
    );
  }

  return (
    <div className="flex w-full flex-col gap-6">
      <PageHeader
        title="Members"
        actions={
          isAdmin ? (
            <button
              type="button"
              className={outlinedButton}
              onClick={() => {
                setInviting(true);
                setShown(null);
              }}
            >
              <UserPlus size={14} aria-hidden />
              Invite
            </button>
          ) : undefined
        }
      />
      {inviting ? (
        <form
          aria-label="Invite"
          onSubmit={(event) => {
            event.preventDefault();
            if (email.trim()) sendInvite();
          }}
          className="border-edge flex flex-wrap items-end gap-3 rounded-[8px] border p-4"
        >
          <label className="text-ink-mid flex min-w-[220px] flex-1 flex-col gap-1 text-[11px]">
            Email address
            <input
              type="email"
              autoFocus
              value={email}
              onChange={({ target: { value } }) => setEmail(value)}
              className={field}
            />
          </label>
          <label className="text-ink-mid flex flex-col gap-1 text-[11px]">
            Role
            <select
              value={role}
              onChange={({ target: { value } }) => setInviteRole(value as Member['role'])}
              className={field}
            >
              {ROLES.map((value) => (
                <option key={value} value={value}>
                  {ROLE_WORDS[value]}
                </option>
              ))}
            </select>
          </label>
          <button
            type="submit"
            className={outlinedButton}
            disabled={!email.trim() || change.isPending}
          >
            Make invitation link
          </button>
          <button type="button" className={outlinedButton} onClick={() => setInviting(false)}>
            Cancel
          </button>
        </form>
      ) : null}
      {shown ? (
        <OneTimeLink link={shown.link} what={shown.what} onDone={() => setShown(null)} />
      ) : null}
      {problem ? (
        <p role="alert" className="text-status m-0 text-[12px]">
          {problem}
        </p>
      ) : null}
      <Section title="People">{list}</Section>
      {isAdmin && pending.length ? (
        <Section title="Pending invitations">
          <table aria-label="Pending invitations" className="w-full table-fixed border-collapse">
            <thead>
              <tr>
                <th scope="col" className={th}>
                  Email address
                </th>
                <th scope="col" className={`${th} w-[120px]`}>
                  Role
                </th>
                <th scope="col" className={`${th} hidden w-[120px] md:table-cell`}>
                  Expires
                </th>
                <th scope="col" className={`${th} w-[220px]`}>
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {pending.map((link) => (
                <tr key={link.id}>
                  <td className={`${td} text-ink truncate`}>{link.email}</td>
                  <td className={`${td} text-ink`}>{ROLE_WORDS[link.role]}</td>
                  <td className={`${td} text-ink-mid hidden text-[11px] md:table-cell`}>
                    {day(link.expiresAt)}
                  </td>
                  <td className={td}>
                    <span className="flex justify-end">
                      <button
                        type="button"
                        className={outlinedButton}
                        disabled={change.isPending}
                        onClick={() => change.mutate(() => revokeInvitation(csrf, link.id, signal))}
                      >
                        Revoke
                      </button>
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Section>
      ) : null}
      <ConfirmDialog
        open={removing !== null}
        onOpenChange={(open) => {
          if (!open) setRemoving(null);
        }}
        title="Remove this person"
        subject={removing?.email}
        facts={[
          { label: 'Sessions', value: 'End at once, in the browser and the CLI' },
          { label: 'Comes back', value: 'Only with a new invitation' },
        ]}
        confirmLabel="Remove"
        destructive
        pending={change.isPending}
        error={removing ? problem : undefined}
        onConfirm={() => {
          const person = removing;
          if (!person) return;
          change.mutate(async () => {
            await removeMember(csrf, person.userId, signal);
            setRemoving(null);
          });
        }}
      />
    </div>
  );
}
