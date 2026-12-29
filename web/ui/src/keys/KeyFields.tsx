import { Plus, X } from 'lucide-react';
import { Badge } from '../redesign/badge';
import { Button } from '../redesign/button';
import { Input } from '../redesign/input';
import { Label } from '../redesign/label';
import type { ApiKeyScope, ObservationPair } from './key-permissions';
import { useKeysSource, type ApiKey } from './source';

export function ScopeBadges({ scopes }: { scopes: ApiKeyScope[] }) {
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {scopes.map((scope) => (
        <Badge key={scope} variant="secondary" className="rounded font-mono">
          {scope}
        </Badge>
      ))}
    </div>
  );
}

export function ApiKeysDocsLink() {
  const { docsHref } = useKeysSource();
  return (
    <a href={docsHref} target="_blank" rel="noopener noreferrer" className="underline">
      See API key docs
    </a>
  );
}

export function ObservationAccess({
  apiKey,
  onAdd,
  onRemove,
}: {
  apiKey: ApiKey;
  onAdd: () => void;
  onRemove: (grantId: string, pair: string) => void;
}) {
  if (!apiKey.scopes.includes('observations:read')) {
    return null;
  }
  const grants = apiKey.observationGrants ?? [];
  return (
    <div className="flex flex-wrap items-center gap-2 text-xs">
      <span className="text-muted-foreground">Observation reads:</span>
      {apiKey.observationReads === 'every_pair' ? <span>Every service and environment</span> : null}
      {apiKey.observationReads === 'none' ? <span>None</span> : null}
      {apiKey.observationReads === 'granted_pairs' ? (
        <>
          {grants.length === 0 ? <span>No pairs granted</span> : null}
          {grants.map((grant) => {
            const pair = `${grant.serviceName} / ${grant.environment}`;
            return (
              <span
                key={grant.id}
                className="bg-muted inline-flex min-w-0 items-center gap-1 rounded px-1.5 py-0.5 font-mono [overflow-wrap:anywhere]"
              >
                {pair}
                <button
                  type="button"
                  className="hover:bg-background shrink-0 rounded p-1"
                  aria-label={`Remove ${pair}`}
                  onClick={() => onRemove(grant.id, pair)}
                >
                  <X className="size-3" />
                </button>
              </span>
            );
          })}
          <Button
            variant="ghost"
            size="sm"
            aria-label={`Add a service and environment to ${apiKey.name}`}
            onClick={onAdd}
          >
            <Plus className="size-3" />
            Add
          </Button>
        </>
      ) : null}
    </div>
  );
}

export function PairInputs({
  pair,
  idPrefix,
  onChange,
}: {
  pair: ObservationPair;
  idPrefix: string;
  onChange: (pair: ObservationPair) => void;
}) {
  return (
    <div className="grid min-w-0 flex-1 grid-cols-2 gap-2">
      <div className="space-y-1">
        <Label htmlFor={`${idPrefix}-service`} className="text-xs">
          Service
        </Label>
        <Input
          id={`${idPrefix}-service`}
          placeholder="e.g., checkout-api"
          value={pair.serviceName}
          onChange={(e) => onChange({ ...pair, serviceName: e.target.value })}
          autoComplete="off"
          data-1p-ignore
          data-lpignore="true"
        />
      </div>
      <div className="space-y-1">
        <Label htmlFor={`${idPrefix}-environment`} className="text-xs">
          Environment
        </Label>
        <Input
          id={`${idPrefix}-environment`}
          placeholder="e.g., production"
          value={pair.environment}
          onChange={(e) => onChange({ ...pair, environment: e.target.value })}
          autoComplete="off"
          data-1p-ignore
          data-lpignore="true"
        />
      </div>
    </div>
  );
}
