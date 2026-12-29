import { QueryClient, QueryClientProvider, useQuery } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import {
  ApiKeys,
  KeysContext,
  presetsFor,
  purposeFor,
  type ApiKey,
  type ApiKeyScope,
  type KeysSource,
} from '.';

const READS: ApiKeyScope[] = ['telemetry:read', 'monitors:read', 'dashboards:read'];
/** What a server's API keys can use when SDK keys come from its ingest route only. */
const AUTOMATION_ONLY: ApiKeyScope[] = [
  ...READS,
  'monitors:write',
  'observations:publish',
  'dashboards:write',
];
const EVERY_SCOPE: ApiKeyScope[] = [
  'deployments:write',
  'telemetry:write',
  'observations:read',
  'workspace:read',
  ...AUTOMATION_ONLY,
];
const TOKEN = `sk-v1.demo.k1.${'a'.repeat(43)}.${'b'.repeat(43)}`;
const createdAt = '2026-11-01T00:00:00Z';

const api = {
  list: vi.fn<(query: { page: number; limit: number }) => { keys: ApiKey[]; total: number }>(),
  createSdkKey: vi.fn<KeysSource['createSdkKey']>(),
  createApiKey: vi.fn<KeysSource['createApiKey']>(),
  revoke: vi.fn<KeysSource['revoke']>(),
  addPair: vi.fn<KeysSource['addPair']>(),
  removePair: vi.fn<KeysSource['removePair']>(),
  toast: { success: vi.fn(), error: vi.fn() },
};

function key(overrides: Partial<ApiKey> = {}): ApiKey {
  return {
    id: 'key-1',
    name: 'checkout',
    tokenType: 'api_key',
    prefix: 'sk-abcde',
    createdAt,
    scopes: ['monitors:read'],
    observationReads: overrides.scopes?.includes('observations:read') ? 'granted_pairs' : 'none',
    observationGrants: [],
    ...overrides,
  };
}

function show(keys: ApiKey[] = [], given: Partial<KeysSource> = {}, total = keys.length) {
  api.list.mockImplementation(() => ({ keys, total }));
  const source: KeysSource = {
    scopes: EVERY_SCOPE,
    useKeys: (query) =>
      useQuery({ queryKey: ['keys', query.page], queryFn: () => Promise.resolve(api.list(query)) }),
    createSdkKey: api.createSdkKey,
    createApiKey: api.createApiKey,
    revoke: api.revoke,
    addPair: api.addPair,
    removePair: api.removePair,
    docsHref: 'https://docs.example.test/keys',
    deploymentsDocsHref: 'https://docs.example.test/deployments',
    sendsAfterRevoke: 'for up to 10 seconds',
    describe: (error) => (error instanceof Error ? error.message : undefined),
    toast: api.toast,
    ...given,
  };
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <KeysContext value={source}>
        <ApiKeys />
      </KeysContext>
    </QueryClientProvider>
  );
}

function openCreate(purpose?: string) {
  fireEvent.click(screen.getByRole('button', { name: 'Create API key' }));
  const dialog = screen.getByRole('dialog', { name: 'Create API key' });
  if (purpose) fireEvent.click(within(dialog).getByRole('radio', { name: purpose }));
  return dialog;
}

function type(within_: HTMLElement, label: string, value: string) {
  fireEvent.change(within(within_).getByLabelText(label), { target: { value } });
}

function press(within_: HTMLElement, name: string) {
  fireEvent.click(within(within_).getByRole('button', { name }));
}

beforeEach(() => {
  vi.resetAllMocks();
  api.createSdkKey.mockResolvedValue({
    token: TOKEN,
    scopes: ['telemetry:write', 'observations:read'],
  });
  api.createApiKey.mockImplementation(({ scopes }) => Promise.resolve({ token: TOKEN, scopes }));
});

describe('The create form', () => {
  it('offers only what a server’s keys can use, and starts on the SDK’s', () => {
    show([], { scopes: AUTOMATION_ONLY });
    const dialog = openCreate();
    const purposes = within(dialog).getByRole('radiogroup', { name: 'Purpose' });
    expect(
      within(purposes)
        .getAllByRole('radio')
        .map((radio) => radio.getAttribute('aria-label'))
    ).toEqual(['SDK & instrumentation', 'Read-only', 'Automation & MCP', 'Custom']);
    expect(within(purposes).getByRole('radio', { name: 'SDK & instrumentation' })).toBeChecked();
    fireEvent.click(within(purposes).getByRole('radio', { name: 'Custom' }));
    expect(dialog).toHaveTextContent('Choose at least one permission.');
    expect(within(dialog).queryByText('Runtime SDK')).not.toBeInTheDocument();
    expect(within(dialog).queryByText('Deployments')).not.toBeInTheDocument();
    expect(within(dialog).queryByLabelText('Read workspace identity')).not.toBeInTheDocument();
    expect(dialog).not.toHaveTextContent('can’t be combined');
  });

  it('leaves out of a purpose the scopes a server lacks', async () => {
    show([], { scopes: AUTOMATION_ONLY });
    const dialog = openCreate('Read-only');
    type(dialog, 'Name', 'client');
    press(dialog, 'Create');
    await screen.findByRole('dialog', { name: 'API key created' });
    expect(api.createApiKey).toHaveBeenCalledWith({
      name: 'client',
      description: undefined,
      scopes: READS,
      observationReads: 'none',
      observationGrants: [],
    });
  });

  it('offers every purpose where keys can use every scope, and starts on Deployment', async () => {
    show();
    const dialog = openCreate();
    expect(within(dialog).getAllByRole('radio')).toHaveLength(6);
    expect(within(dialog).getByRole('radio', { name: 'Deployment' })).toBeChecked();
    type(dialog, 'Name', ' deploys ');
    type(dialog, 'Description (optional)', ' CI ');
    press(dialog, 'Create');
    const created = await screen.findByRole('dialog', { name: 'API key created' });
    expect(api.createApiKey).toHaveBeenCalledWith({
      name: 'deploys',
      description: 'CI',
      scopes: ['deployments:write'],
      observationReads: 'none',
      observationGrants: [],
    });
    expect(created).not.toHaveTextContent('STRUCT_INGEST_KEY');
    expect(within(created).getByRole('link', { name: 'See webhook docs' })).toHaveAttribute(
      'href',
      'https://docs.example.test/deployments'
    );
  });

  it('requires selected SDK pairs unless every service is explicitly chosen', async () => {
    show();
    const dialog = openCreate('SDK & instrumentation');
    expect(within(dialog).getByRole('radio', { name: 'Selected pairs' })).toBeChecked();
    type(dialog, 'Name', 'checkout');
    const create = within(dialog).getByRole('button', { name: 'Create' });
    expect(create).toBeDisabled();
    type(dialog, 'Service', ' api ');
    expect(create).toBeDisabled();
    type(dialog, 'Environment', 'prod');
    press(dialog, 'Add another');
    fireEvent.change(within(dialog).getAllByLabelText('Service')[1], { target: { value: 'api' } });
    fireEvent.change(within(dialog).getAllByLabelText('Environment')[1], {
      target: { value: 'prod ' },
    });
    fireEvent.click(create);
    await screen.findByRole('dialog', { name: 'API key created' });
    expect(api.createSdkKey).toHaveBeenCalledWith({
      name: 'checkout',
      description: undefined,
      observationGrants: [{ serviceName: 'api', environment: 'prod' }],
    });
    expect(api.createApiKey).not.toHaveBeenCalled();
  });

  it('omits the pairs, never sending an empty list, for every service and environment', async () => {
    show();
    const dialog = openCreate('SDK & instrumentation');
    type(dialog, 'Name', 'checkout');
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Every service and environment' }));
    expect(dialog).toHaveTextContent('future services and environments');
    expect(within(dialog).queryByLabelText('Service')).not.toBeInTheDocument();
    press(dialog, 'Create');
    await screen.findByRole('dialog', { name: 'API key created' });
    expect(api.createSdkKey).toHaveBeenCalledWith({ name: 'checkout', description: undefined });
  });

  it('clears broad access on a purpose that reads no configuration', () => {
    show();
    const dialog = openCreate('SDK & instrumentation');
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Every service and environment' }));
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Telemetry only' }));
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Custom' }));
    expect(within(dialog).getByLabelText('Send telemetry')).toBeChecked();
    fireEvent.click(within(dialog).getByLabelText('Read configured observations'));
    expect(within(dialog).getByRole('radio', { name: 'Selected pairs' })).toBeChecked();
  });

  it('keeps SDK and automation permissions apart in Custom', () => {
    show();
    const dialog = openCreate('Custom');
    const send = within(dialog).getByLabelText('Send telemetry');
    const publish = within(dialog).getByLabelText('Publish and verify observations');
    fireEvent.click(send);
    expect(publish).toBeDisabled();
    fireEvent.click(send);
    fireEvent.click(publish);
    expect(send).toBeDisabled();
    expect(within(dialog).getByLabelText('Record deployments')).toBeEnabled();
  });

  it('counts a name by characters, as the server does, and refuses an unprintable one', () => {
    show([], { scopes: AUTOMATION_ONLY });
    const dialog = openCreate();
    type(dialog, 'Name', 'checkout');
    type(dialog, 'Environment', 'prod');
    const create = within(dialog).getByRole('button', { name: 'Create' });
    for (const [service, allowed] of [
      ['\u{1F680}'.repeat(255), true],
      ['a'.repeat(256), false],
      ['checkout\tapi', false],
      ['checkout api', true],
    ] as const) {
      type(dialog, 'Service', service);
      expect((create as HTMLButtonElement).disabled).toBe(!allowed);
    }
  });

  it('cannot be left while a key is being made, so its secret is not missed', async () => {
    let answer: (key: { token: string; scopes: ApiKeyScope[] }) => void = () => undefined;
    api.createApiKey.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    show();
    const dialog = openCreate('Read-only');
    type(dialog, 'Name', 'client');
    press(dialog, 'Create');
    expect(within(dialog).getByRole('button', { name: 'Cancel' })).toBeDisabled();
    fireEvent.keyDown(dialog, { key: 'Escape' });
    expect(dialog).toBeInTheDocument();
    answer({ token: TOKEN, scopes: READS });
    expect(await screen.findByText(TOKEN)).toBeInTheDocument();
    expect(api.createApiKey).toHaveBeenCalledOnce();
  });

  it('says why a key was not made, and keeps the form to try again', async () => {
    api.createApiKey.mockRejectedValueOnce(new Error('Struct cannot create API keys right now.'));
    show();
    const dialog = openCreate('Read-only');
    type(dialog, 'Name', 'client');
    press(dialog, 'Create');
    await waitFor(() =>
      expect(api.toast.error).toHaveBeenCalledWith('Struct cannot create API keys right now.')
    );
    expect(within(dialog).getByLabelText('Name')).toHaveValue('client');
    press(dialog, 'Create');
    expect(await screen.findByText(TOKEN)).toBeInTheDocument();
  });
});

describe('A new key', () => {
  it('is shown and copied once, and gone after Done', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    show();
    const dialog = openCreate('SDK & instrumentation');
    type(dialog, 'Name', 'checkout');
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Every service and environment' }));
    press(dialog, 'Create');
    const created = await screen.findByRole('dialog', { name: 'API key created' });
    expect(within(created).getByText(TOKEN).closest('.ph-no-capture')).not.toBeNull();
    expect(created).toHaveTextContent('Set STRUCT_INGEST_KEY in your service environment.');
    press(created, 'Copy API key');
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(TOKEN));
    press(created, 'Done');
    expect(screen.queryByText(TOKEN)).not.toBeInTheDocument();
  });
});

describe('The keys', () => {
  it('show their purpose, prefix, expiry, permissions and what they read', async () => {
    show(
      [
        key({
          id: 'old',
          name: 'all',
          tokenType: 'ingest_key',
          prefix: 'pk-v2.demo',
          scopes: ['observations:read', 'telemetry:write'],
          observationReads: 'every_pair',
        }),
        key({ id: 'new', name: 'restricted', scopes: ['observations:read'] }),
        key({ id: 'ended', name: 'ended', expiresAt: '2026-01-01T00:00:00Z' }),
      ],
      { scopes: AUTOMATION_ONLY }
    );
    const [all, restricted, ended] = within(
      await screen.findByRole('list', { name: 'API keys' })
    ).getAllByRole('listitem');
    expect(all).toHaveTextContent('SDK & instrumentation');
    expect(all).toHaveTextContent('Legacy ingest');
    expect(all).toHaveTextContent('No expiry');
    expect(all).toHaveTextContent('pk-v2.demo...');
    expect(all).toHaveTextContent('Every service and environment');
    expect(within(all).queryByRole('button', { name: /Add a service/ })).not.toBeInTheDocument();
    expect(restricted).toHaveTextContent('Custom');
    expect(restricted).toHaveTextContent('No pairs granted');
    expect(ended).toHaveTextContent('Expired');
  });

  it('come a page at a time', async () => {
    show([key()], {}, 21);
    fireEvent.click(await screen.findByRole('button', { name: 'Next' }));
    await waitFor(() => expect(api.list).toHaveBeenLastCalledWith({ page: 1, limit: 20 }));
    expect(await screen.findByText('Page 2 · 21 active keys')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();
  });

  it('that could not be read are not said to be missing', async () => {
    api.list.mockImplementationOnce(() => {
      throw new Error('busy');
    });
    show([key()]);
    expect(await screen.findByRole('alert')).toHaveTextContent('Could not load API keys.');
    expect(screen.queryByText('No API keys yet')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByText('checkout')).toBeInTheDocument();
  });

  it('are revoked after asking, which says what stops and when', async () => {
    const sender = key({ id: 'key-2', name: 'sender', scopes: ['telemetry:write'] });
    const reader = key({ name: 'agent' });
    show([reader, sender]);
    fireEvent.click(await screen.findByRole('button', { name: 'Revoke agent' }));
    let dialog = screen.getByRole('dialog', { name: 'Revoke API key' });
    expect(dialog).toHaveTextContent('MCP clients using this key will immediately stop');
    expect(dialog).not.toHaveTextContent('Telemetry can keep arriving');
    press(dialog, 'Cancel');
    fireEvent.click(screen.getByRole('button', { name: 'Revoke sender' }));
    dialog = screen.getByRole('dialog', { name: 'Revoke API key' });
    expect(dialog).toHaveTextContent('Telemetry can keep arriving for up to 10 seconds.');
    expect(dialog).not.toHaveTextContent('MCP clients');
    press(dialog, 'Revoke Key');
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(api.revoke).toHaveBeenCalledExactlyOnceWith(sender);
    expect(api.toast.success).toHaveBeenCalledWith('API key revoked');
  });

  it('stay when a revoke fails, with its dialog open and the reason said', async () => {
    api.revoke.mockRejectedValue(new Error('Struct is busy. Try again later.'));
    show([key()]);
    fireEvent.click(await screen.findByRole('button', { name: 'Revoke checkout' }));
    const dialog = screen.getByRole('dialog', { name: 'Revoke API key' });
    press(dialog, 'Revoke Key');
    await waitFor(() =>
      expect(api.toast.error).toHaveBeenCalledWith('Struct is busy. Try again later.')
    );
    expect(dialog).toBeInTheDocument();
    expect(within(dialog).getByRole('button', { name: 'Revoke Key' })).toBeEnabled();
  });

  it('gain and lose the pairs they read, and an unfinished pair does not carry over', async () => {
    const first = key({
      name: 'first',
      scopes: ['observations:read'],
      observationGrants: [{ id: 'grant-1', serviceName: 'api', environment: 'prod' }],
    });
    show([first, key({ id: 'key-2', name: 'second', scopes: ['observations:read'] })]);
    fireEvent.click(
      await screen.findByRole('button', { name: 'Add a service and environment to second' })
    );
    type(screen.getByRole('dialog'), 'Service', 'payments');
    press(screen.getByRole('dialog'), 'Cancel');
    fireEvent.click(screen.getByRole('button', { name: 'Add a service and environment to first' }));
    const adding = screen.getByRole('dialog');
    expect(within(adding).getByLabelText('Service')).toHaveValue('');
    type(adding, 'Service', ' api ');
    type(adding, 'Environment', 'dev');
    press(adding, 'Add');
    await waitFor(() => expect(adding).not.toBeInTheDocument());
    expect(api.addPair).toHaveBeenCalledWith(first, { serviceName: 'api', environment: 'dev' });
    fireEvent.click(screen.getByRole('button', { name: 'Remove api / prod' }));
    const removing = screen.getByRole('dialog');
    expect(removing).toHaveTextContent('running processes keep what they already installed');
    expect(removing).toHaveTextContent('This is the last pair');
    press(removing, 'Remove');
    await waitFor(() => expect(removing).not.toBeInTheDocument());
    expect(api.removePair).toHaveBeenCalledWith(first, 'grant-1');
  });
});

describe('A purpose', () => {
  it('names a key’s scopes whether or not the form offers it', () => {
    expect(purposeFor(READS, AUTOMATION_ONLY)).toBe('Read-only');
    expect(purposeFor(['telemetry:write'], AUTOMATION_ONLY)).toBe('Telemetry only');
    expect(purposeFor(['deployments:write'], AUTOMATION_ONLY)).toBe('Deployment');
    expect(purposeFor(['telemetry:read', 'monitors:read'], AUTOMATION_ONLY)).toBe('Custom');
    expect(purposeFor([], AUTOMATION_ONLY)).toBe('Custom');
    expect(presetsFor([]).map(({ id }) => id)).toEqual(['sdk', 'custom']);
  });
});
