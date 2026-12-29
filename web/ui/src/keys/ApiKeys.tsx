import { useState, type ReactNode } from 'react';
import { Check, Copy, KeyRound, Loader2, Plus, Trash2 } from 'lucide-react';
import { Badge } from '../redesign/badge';
import { Button } from '../redesign/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../redesign/dialog';
import { Skeleton } from '../redesign/skeleton';
import { useClipboardFeedback } from '../redesign/useClipboardFeedback';
import { SettingsCard } from '../settings/SettingsCard';
import { CreateApiKeyDialog } from './CreateApiKeyDialog';
import {
  AUTOMATION_SCOPES,
  cleanPair,
  EMPTY_PAIR,
  isCompletePair,
  purposeFor,
} from './key-permissions';
import { ApiKeysDocsLink, ObservationAccess, PairInputs, ScopeBadges } from './KeyFields';
import { useKeysSource, type ApiKey, type NewKey } from './source';

const LIST_LIMIT = 20;

function ExpiryBadge({ expiresAt }: { expiresAt?: string | null }) {
  if (!expiresAt) {
    return <Badge variant="outline">No expiry</Badge>;
  }
  if (new Date(expiresAt) < new Date()) {
    return <Badge variant="destructive">Expired</Badge>;
  }
  return <Badge variant="secondary">Expires {new Date(expiresAt).toLocaleDateString()}</Badge>;
}

/** Asks before one change to a key. It stays open while the change runs. */
function KeyDialog({
  open,
  title,
  description,
  confirmLabel,
  destructive = false,
  blocked = false,
  pending,
  onConfirm,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  description: ReactNode;
  confirmLabel: string;
  destructive?: boolean;
  blocked?: boolean;
  pending: boolean;
  onConfirm: () => void;
  onClose: () => void;
  children?: ReactNode;
}) {
  // A dialog stays open while its request runs, so a late answer can't close a later dialog.
  const close = () => {
    if (!pending) onClose();
  };
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) close();
      }}
    >
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        {children}
        <DialogFooter>
          <Button variant="outline" disabled={pending} onClick={close}>
            Cancel
          </Button>
          <Button
            variant={destructive ? 'destructive' : 'default'}
            disabled={pending || blocked}
            onClick={onConfirm}
          >
            {pending ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : null}
            {confirmLabel}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/**
 * The API Keys card of Settings: the active keys a page at a time, making one, whose secret is
 * shown once, revoking one, and the pairs an SDK's key may read. Inside a `KeysContext`.
 */
export function ApiKeys() {
  const source = useKeysSource();
  const [page, setPage] = useState(0);
  const [creating, setCreating] = useState(false);
  const [newKey, setNewKey] = useState<NewKey | null>(null);
  const { copy, copiedKey, reset } = useClipboardFeedback();
  const [revokeTarget, setRevokeTarget] = useState<ApiKey | null>(null);
  const [addPairTarget, setAddPairTarget] = useState<ApiKey | null>(null);
  const [newPair, setNewPair] = useState(EMPTY_PAIR);
  const [removeGrantTarget, setRemoveGrantTarget] = useState<{
    key: ApiKey;
    grantId: string;
    pair: string;
  } | null>(null);
  // One dialog is open at a time, and it stays open while its change runs.
  const [pending, setPending] = useState(false);

  const { data, isLoading, isError, refetch } = source.useKeys({ page, limit: LIST_LIMIT });
  const loaded = !isLoading && !isError;
  const keys = data?.keys ?? [];
  const totalKeys = data?.total ?? keys.length;
  const reportsDeployments = source.scopes.includes('deployments:write');

  const change = async (
    work: () => Promise<unknown>,
    words: { done: string; failed: string },
    onDone: () => void
  ) => {
    setPending(true);
    try {
      await work();
      onDone();
      source.toast.success(words.done);
    } catch (error) {
      source.toast.error(source.describe(error) ?? words.failed);
    } finally {
      setPending(false);
    }
  };

  const revoke = (key: ApiKey) =>
    change(
      () => source.revoke(key),
      { done: 'API key revoked', failed: 'Failed to revoke API key' },
      () => {
        setRevokeTarget(null);
        if (page > 0 && keys.length === 1) {
          setPage(page - 1);
        }
      }
    );

  const resetAddPairDialog = () => {
    setAddPairTarget(null);
    setNewPair(EMPTY_PAIR);
  };

  const closeSecretDialog = () => {
    setNewKey(null);
    reset();
  };

  return (
    <>
      <SettingsCard
        title="API Keys"
        description={
          <>
            Connect an SDK{reportsDeployments ? ', report deployments' : ''} or automate your
            workspace. Keep keys secret and out of frontend code. <ApiKeysDocsLink />
          </>
        }
        action={
          <Button onClick={() => setCreating(true)}>
            <Plus className="h-4 w-4" />
            Create API key
          </Button>
        }
      >
        <div className="space-y-4">
          {isLoading ? <Skeleton className="h-[200px] w-full" /> : null}
          {isError ? (
            <div
              role="alert"
              className="flex items-center justify-between gap-2 rounded-md border p-3 text-sm"
            >
              Could not load API keys.
              <Button variant="outline" size="sm" onClick={() => void refetch()}>
                Try again
              </Button>
            </div>
          ) : null}
          {loaded && keys.length === 0 ? (
            <div className="text-muted-foreground rounded-md border border-dashed px-4 py-8 text-center">
              <KeyRound className="mx-auto mb-3 h-8 w-8 opacity-50" />
              <p className="text-foreground font-medium">
                {page === 0 ? 'No API keys yet' : 'No more API keys'}
              </p>
              {page === 0 ? (
                <p className="mt-1 text-sm">
                  Choose SDK &amp; instrumentation to send telemetry and read configured
                  Observations.
                </p>
              ) : null}
            </div>
          ) : null}
          {loaded && keys.length > 0 ? (
            <ul aria-label="API keys" className="divide-y border-y">
              {keys.map((key) => (
                <li key={key.id} className="flex items-start justify-between gap-2 py-4">
                  <div className="min-w-0 space-y-2 text-sm">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium [overflow-wrap:anywhere]">{key.name}</span>
                      <Badge variant="outline">{purposeFor(key.scopes, source.scopes)}</Badge>
                      {key.tokenType === 'ingest_key' ? (
                        <Badge variant="outline">Legacy ingest</Badge>
                      ) : null}
                      <ExpiryBadge expiresAt={key.expiresAt} />
                    </div>
                    <div className="text-muted-foreground flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
                      <code className="bg-muted rounded px-1.5 py-0.5 font-mono text-xs">
                        {key.prefix}...
                      </code>
                      <span>Created {new Date(key.createdAt).toLocaleDateString()}</span>
                      {key.description ? (
                        <span className="[overflow-wrap:anywhere]">{key.description}</span>
                      ) : null}
                    </div>
                    <ScopeBadges scopes={key.scopes} />
                    <ObservationAccess
                      apiKey={key}
                      onAdd={() => setAddPairTarget(key)}
                      onRemove={(grantId, pair) => setRemoveGrantTarget({ key, grantId, pair })}
                    />
                  </div>
                  <Button
                    variant="ghost"
                    size="sm"
                    aria-label={`Revoke ${key.name}`}
                    onClick={() => setRevokeTarget(key)}
                  >
                    <Trash2 className="text-destructive skin:text-status h-4 w-4" />
                  </Button>
                </li>
              ))}
            </ul>
          ) : null}
          {page > 0 || totalKeys > LIST_LIMIT ? (
            <nav aria-label="API key pages" className="flex flex-wrap items-center gap-2">
              <span className="text-muted-foreground mr-auto text-xs">
                Page {page + 1}
                {data ? ` · ${totalKeys} active keys` : null}
              </span>
              <Button
                variant="outline"
                size="sm"
                disabled={page === 0 || isLoading}
                onClick={() => setPage(page - 1)}
              >
                Previous
              </Button>
              <Button
                variant="outline"
                size="sm"
                disabled={(page + 1) * LIST_LIMIT >= totalKeys || isLoading}
                onClick={() => setPage(page + 1)}
              >
                Next
              </Button>
            </nav>
          ) : null}
        </div>
      </SettingsCard>

      {creating ? (
        <CreateApiKeyDialog
          onClose={() => setCreating(false)}
          onCreated={(key) => {
            setCreating(false);
            setNewKey(key);
            setPage(0);
          }}
        />
      ) : null}

      <KeyDialog
        open={revokeTarget !== null}
        title="Revoke API key"
        description={
          <>
            Are you sure you want to revoke <strong>{revokeTarget?.name}</strong>? Anything using
            this key will lose access.
            {revokeTarget?.scopes.some((scope) => AUTOMATION_SCOPES.has(scope))
              ? ' Any CLI scripts, CI jobs, or MCP clients using this key will immediately stop authenticating.'
              : null}
            {revokeTarget?.scopes.includes('observations:read')
              ? ' Running processes keep the observations they already installed, so stop those first.'
              : null}
            {revokeTarget?.scopes.includes('telemetry:write')
              ? ` Telemetry can keep arriving ${source.sendsAfterRevoke}.`
              : null}{' '}
            This cannot be undone.
          </>
        }
        confirmLabel="Revoke Key"
        destructive
        pending={pending}
        onConfirm={() => {
          if (revokeTarget) void revoke(revokeTarget);
        }}
        onClose={() => setRevokeTarget(null)}
      />

      <KeyDialog
        open={addPairTarget !== null}
        title="Add a service and environment"
        description={
          <>
            Let <strong>{addPairTarget?.name}</strong> read configured observations for one more
            service and environment. Names must match exactly what the service reports.
          </>
        }
        confirmLabel="Add"
        blocked={!isCompletePair(newPair)}
        pending={pending}
        onConfirm={() => {
          if (!addPairTarget) return;
          void change(
            () => source.addPair(addPairTarget, cleanPair(newPair)),
            {
              done: 'Service and environment added',
              failed: 'Failed to add service and environment',
            },
            resetAddPairDialog
          );
        }}
        onClose={resetAddPairDialog}
      >
        <div className="py-4">
          <PairInputs pair={newPair} idPrefix="api-key-new-pair" onChange={setNewPair} />
        </div>
      </KeyDialog>

      <KeyDialog
        open={removeGrantTarget !== null}
        title="Remove this service and environment"
        description={
          <>
            <strong>{removeGrantTarget?.key.name}</strong> will stop reading configured observations
            for <strong>{removeGrantTarget?.pair}</strong>. This stops future downloads only:
            running processes keep what they already installed, so stop those observations first.
            {removeGrantTarget?.key.observationGrants?.length === 1
              ? ' This is the last pair. The key won’t read any configurations until you add a pair.'
              : null}
          </>
        }
        confirmLabel="Remove"
        destructive
        pending={pending}
        onConfirm={() => {
          if (!removeGrantTarget) return;
          void change(
            () => source.removePair(removeGrantTarget.key, removeGrantTarget.grantId),
            {
              done: 'Service and environment removed',
              failed: 'Failed to remove service and environment',
            },
            () => setRemoveGrantTarget(null)
          );
        }}
        onClose={() => setRemoveGrantTarget(null)}
      />

      <Dialog
        open={newKey !== null}
        onOpenChange={(open) => {
          if (!open) {
            closeSecretDialog();
          }
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>API key created</DialogTitle>
            <DialogDescription>
              Copy your API key now. You won&apos;t be able to see it again.
            </DialogDescription>
          </DialogHeader>
          {newKey ? (
            <div className="ph-no-capture min-w-0 space-y-4 py-2">
              <div className="flex gap-2">
                <code className="bg-muted min-w-0 flex-1 select-all break-all rounded-md border px-3 py-2 font-mono text-sm">
                  {newKey.token}
                </code>
                <Button
                  variant="outline"
                  size="icon"
                  aria-label="Copy API key"
                  onClick={() => copy('api-key', newKey.token, 'API key')}
                >
                  {copiedKey ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
                </Button>
              </div>
              <div className="rounded-md border p-3 text-sm">
                <p className="font-medium">Save this key securely</p>
                <p className="text-muted-foreground mt-1">
                  {newKey.scopes.includes('telemetry:write') ? (
                    <>
                      Set <code>STRUCT_INGEST_KEY</code> in your service environment.{' '}
                    </>
                  ) : null}
                  {source.deploymentsDocsHref && newKey.scopes.includes('deployments:write') ? (
                    <>
                      <a
                        href={source.deploymentsDocsHref}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="underline"
                      >
                        See webhook docs
                      </a>
                      .{' '}
                    </>
                  ) : null}
                  Do not commit it or put it in frontend code.
                </p>
              </div>
            </div>
          ) : null}
          <DialogFooter>
            <Button onClick={closeSecretDialog}>Done</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
