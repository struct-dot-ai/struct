import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Loader2, Plus, X } from 'lucide-react';
import { Button } from '../redesign/button';
import { Checkbox } from '../redesign/checkbox';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../redesign/dialog';
import { Input } from '../redesign/input';
import { Label } from '../redesign/label';
import { RadioGroup, RadioGroupItem } from '../redesign/radio-group';
import {
  AUTOMATION_SCOPES,
  cleanPair,
  EMPTY_PAIR,
  isCompletePair,
  presetsFor,
  RUNTIME_SCOPES,
  scopeGroupsFor,
  supportedScopes,
  type ApiKeyScope,
  type ObservationPair,
} from './key-permissions';
import { ApiKeysDocsLink, PairInputs, ScopeBadges } from './KeyFields';
import { useKeysSource, type NewKey } from './source';

const READ_SUMMARY = {
  none: 'No Observation configuration reads.',
  every_pair: 'Reads configurations for every service and environment.',
  granted_pairs: 'Reads configurations only for selected pairs.',
};

// A row of the create form: its id only keeps React's row identity across removals.
type DraftPair = ObservationPair & { draftId: number };

let lastDraftId = 0;

function newDraftPair(): DraftPair {
  lastDraftId += 1;
  return { ...EMPTY_PAIR, draftId: lastDraftId };
}

export function CreateApiKeyDialog({
  onClose,
  onCreated,
}: {
  onClose: () => void;
  onCreated: (key: NewKey) => void;
}) {
  const source = useKeysSource();
  const presets = useMemo(() => presetsFor(source.scopes), [source.scopes]);
  const groups = useMemo(() => scopeGroupsFor(source.scopes), [source.scopes]);
  const [first] = useState(() => presets.find(({ id }) => id === 'deployment') ?? presets[0]);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [purpose, setPurpose] = useState(first.id);
  const [scopes, setScopes] = useState<ApiKeyScope[]>(first.scopes ?? []);
  const [everyPair, setEveryPair] = useState(false);
  const [pairs, setPairs] = useState<DraftPair[]>(() => [newDraftPair()]);
  const [pending, setPending] = useState(false);
  const addPairButton = useRef<HTMLButtonElement>(null);
  const previousPairCount = useRef(pairs.length);
  useLayoutEffect(() => {
    // Keep the new inputs and the next action above the fixed permissions footer.
    if (pairs.length > previousPairCount.current) {
      const button = addPairButton.current;
      button?.form
        ?.querySelector<HTMLInputElement>(`#api-key-pair-${pairs.length - 1}-service`)
        ?.focus();
      button?.scrollIntoView?.({ block: 'nearest' });
    }
    previousPairCount.current = pairs.length;
  }, [pairs.length]);
  const readsObservations = scopes.includes('observations:read');
  const hasRuntimeScope = scopes.some((scope) => RUNTIME_SCOPES.has(scope));
  const hasAutomationScope = scopes.some((scope) => AUTOMATION_SCOPES.has(scope));
  const selectedAccess = everyPair ? 'every_pair' : 'granted_pairs';
  const observationReads = readsObservations ? selectedAccess : 'none';
  const needsPairs = observationReads === 'granted_pairs';
  const canCreate =
    !pending &&
    name.trim().length > 0 &&
    Array.from(name.trim()).length <= 255 &&
    scopes.length > 0 &&
    !(hasRuntimeScope && hasAutomationScope) &&
    (!needsPairs || (pairs.length > 0 && pairs.every(isCompletePair)));

  const create = () => {
    const details = { name: name.trim(), description: description.trim() || undefined };
    // A repeated pair is the same permission, but the server rejects duplicates.
    const observationGrants = needsPairs
      ? [...new Map(pairs.map(cleanPair).map((pair) => [JSON.stringify(pair), pair])).values()]
      : [];
    // The SDK route also works before signed API issuance is enabled.
    // Omitting grants there means every pair, never an empty selection.
    return purpose === 'sdk'
      ? source.createSdkKey(everyPair ? details : { ...details, observationGrants })
      : source.createApiKey({ ...details, scopes, observationReads, observationGrants });
  };

  const handleCreate = async () => {
    if (!canCreate) {
      return;
    }
    setPending(true);
    try {
      onCreated(await create());
    } catch (error) {
      source.toast.error(source.describe(error) ?? 'Failed to create API key');
      setPending(false);
    }
  };

  const choosePurpose = (id: string) => {
    setPurpose(id);
    const preset = presets.find((item) => item.id === id);
    if (preset?.scopes) {
      setScopes(preset.scopes);
      setEveryPair(false);
    } else {
      setScopes((current) => supportedScopes(current, source.scopes));
    }
  };

  const toggleScope = (scope: ApiKeyScope, checked: boolean) => {
    if (scope === 'observations:read' && !checked) {
      setEveryPair(false);
    }
    setScopes((current) =>
      checked ? [...current, scope] : current.filter((existing) => existing !== scope)
    );
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !pending) {
          onClose();
        }
      }}
    >
      <DialogContent className="max-h-[calc(100dvh-2rem)] max-w-[620px] grid-rows-[auto_minmax(0,1fr)_auto] gap-3 p-5">
        <DialogHeader className="pr-5">
          <DialogTitle>Create API key</DialogTitle>
          <DialogDescription>
            You’ll see the secret once. You can’t change its scopes later. <ApiKeysDocsLink />.
          </DialogDescription>
        </DialogHeader>
        <form
          id="create-api-key"
          className="-mx-1 min-w-0 overflow-y-auto px-1 py-1"
          autoComplete="off"
          data-1p-ignore
          data-lpignore="true"
          onSubmit={(e) => {
            e.preventDefault();
            void handleCreate();
          }}
        >
          <fieldset disabled={pending} className="min-w-0 space-y-3">
            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-2">
                <Label htmlFor="api-key-name">Name</Label>
                <Input
                  id="api-key-name"
                  name="api-key-name"
                  placeholder="e.g. Checkout production"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  autoComplete="off"
                  data-1p-ignore
                  data-lpignore="true"
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="api-key-description">Description (optional)</Label>
                <Input
                  id="api-key-description"
                  name="api-key-description"
                  placeholder="What uses this key?"
                  value={description}
                  onChange={(e) => setDescription(e.target.value)}
                  autoComplete="off"
                  data-1p-ignore
                  data-lpignore="true"
                />
              </div>
            </div>
            <div className="space-y-2">
              <p id="key-purpose" className="text-xs font-medium">
                Purpose
              </p>
              <RadioGroup
                aria-labelledby="key-purpose"
                className="gap-2 sm:grid-cols-2"
                value={purpose}
                onValueChange={choosePurpose}
              >
                {presets.map(({ id, label, help }) => (
                  <Label
                    key={id}
                    htmlFor={`purpose-${id}`}
                    className="hover:bg-muted/50 has-[[aria-checked=true]]:bg-muted has-[[aria-checked=true]]:border-foreground/50 cursor-pointer items-start rounded-md border p-2"
                  >
                    <RadioGroupItem id={`purpose-${id}`} value={id} aria-label={label} />
                    <span className="space-y-0.5 leading-4">
                      <span className="block">{label}</span>
                      <span className="text-muted-foreground block text-xs font-normal">
                        {help}
                      </span>
                    </span>
                  </Label>
                ))}
              </RadioGroup>
            </div>
            {purpose === 'custom' ? (
              <fieldset className="space-y-3">
                {groups.some(({ id }) => id === 'runtime') ? (
                  <legend className="text-muted-foreground text-xs">
                    Runtime SDK and workspace automation permissions can’t be combined.
                  </legend>
                ) : null}
                {groups.map((group) => {
                  const groupDisabled =
                    (group.id === 'runtime' && hasAutomationScope) ||
                    (group.id === 'automation' && hasRuntimeScope);
                  return (
                    <div key={group.id} className="space-y-2">
                      <p className="text-xs font-medium">{group.title}</p>
                      <div className="grid gap-2 sm:grid-cols-2">
                        {group.options.map(({ scope, label }) => (
                          <div key={scope} className="flex items-center gap-2">
                            <Checkbox
                              id={`api-key-scope-${scope}`}
                              className="peer"
                              checked={scopes.includes(scope)}
                              disabled={groupDisabled}
                              onCheckedChange={(checked) => toggleScope(scope, checked === true)}
                            />
                            <Label htmlFor={`api-key-scope-${scope}`}>{label}</Label>
                          </div>
                        ))}
                      </div>
                    </div>
                  );
                })}
              </fieldset>
            ) : null}
            {readsObservations ? (
              <div className="space-y-3 border-t pt-3">
                <p id="observation-access" className="text-xs font-medium">
                  Observation configuration access
                </p>
                <RadioGroup
                  aria-labelledby="observation-access"
                  className="flex flex-wrap gap-x-5 gap-y-2"
                  value={selectedAccess}
                  onValueChange={(value) => setEveryPair(value === 'every_pair')}
                >
                  <Label htmlFor="selected-pairs">
                    <RadioGroupItem id="selected-pairs" value="granted_pairs" />
                    Selected pairs
                  </Label>
                  <Label htmlFor="every-pair">
                    <RadioGroupItem id="every-pair" value="every_pair" />
                    Every service and environment
                  </Label>
                </RadioGroup>
                {everyPair ? (
                  <p className="text-muted-foreground text-xs">
                    This includes future services and environments. To narrow access later, replace
                    the key.
                  </p>
                ) : (
                  <>
                    {pairs.map((pair, index) => (
                      <div key={pair.draftId} className="flex items-end gap-2">
                        <PairInputs
                          pair={pair}
                          idPrefix={`api-key-pair-${index}`}
                          onChange={(updated) =>
                            setPairs((current) =>
                              current.map((existing) =>
                                existing.draftId === pair.draftId
                                  ? { ...updated, draftId: pair.draftId }
                                  : existing
                              )
                            )
                          }
                        />
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove pair ${index + 1}`}
                          disabled={pairs.length === 1}
                          onClick={() =>
                            setPairs((current) => current.filter((_, i) => i !== index))
                          }
                        >
                          <X className="h-4 w-4" />
                        </Button>
                      </div>
                    ))}
                    <div className="flex flex-wrap items-center gap-2">
                      <Button
                        ref={addPairButton}
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={pairs.length >= 100}
                        onClick={() => setPairs((current) => [...current, newDraftPair()])}
                      >
                        <Plus className="mr-1 h-3 w-3" />
                        Add another
                      </Button>
                      <p className="text-muted-foreground text-xs">
                        Use exact names. You can add or remove pairs later.
                      </p>
                    </div>
                  </>
                )}
              </div>
            ) : null}
          </fieldset>
        </form>
        <div className="min-w-0 space-y-3 border-t pt-3">
          <div aria-live="polite" className="space-y-1.5 text-xs">
            <p className="font-medium">Permissions</p>
            {scopes.length > 0 ? (
              <ScopeBadges scopes={scopes} />
            ) : (
              <p>Choose at least one permission.</p>
            )}
            <p className="text-muted-foreground">{READ_SUMMARY[observationReads]}</p>
          </div>
          <DialogFooter className="flex-row justify-end gap-2">
            <Button variant="outline" disabled={pending} onClick={onClose}>
              Cancel
            </Button>
            <Button type="submit" form="create-api-key" disabled={!canCreate}>
              {pending ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
              Create
            </Button>
          </DialogFooter>
        </div>
      </DialogContent>
    </Dialog>
  );
}
