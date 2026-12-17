/**
 * A local HTTP fixture that behaves like the Struct OAuth and API endpoints the
 * CLI uses, plus helpers to run the built CLI as a real process with an
 * isolated HOME and piped (non-TTY) stdio.
 */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, realpath, rm } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const cli = fileURLToPath(new URL('../../dist/index.js', import.meta.url));

const id = (prefix) => `${prefix}-${randomBytes(6).toString('hex')}`;

export async function startStruct() {
  const state = {
    blobRequests: [],
    workspaces: {
      't-acme': { name: 'Acme' },
      't-demo': { name: 'DemoCo' },
    },
    /** Workspace the "person" picks on the approval page. */
    approve: 't-acme',
    deny: false,
    deviceEnabled: true,
    deviceApproved: false,
    deviceCodes: new Map(),
    codes: new Map(),
    grants: new Map(),
    access: new Map(),
    /** When each issued access token expires (ms); tokens set by a test without one never do. */
    accessExpiresAt: new Map(),
    refresh: new Map(),
    requests: [],
    refreshCalls: 0,
    refreshDelayMs: 0,
    refreshStatus: null, // e.g. 503 to simulate a transient failure
    revokeStatus: null,
    codeExchangeStatus: null, // e.g. 503: the authorization code exchange fails
    meCalls: 0,
    /** Saved reports, each in one workspace; versions oldest first. */
    artifacts: [],
    artifactStatus: null, // e.g. 403 to refuse every artifact request
    artifactBody: null, // the body of that refusal (default: { detail: 'Fixture refusal' })
    artifactLostAfterWrite: null, // e.g. 502 or { status: 500, detail }: save the write, then answer that
    artifactDelayMs: 0, // wait this long before answering any artifact request
    pdfBodies: [],
    /** Report creates and appends, in order: { action, id?, body }. */
    artifactWrites: [],
    /** Awaited before answering GET /api/me, with the request (to act while a token is checked). */
    beforeMe: null,
    /** Awaited after a refresh token is consumed, before the renewed pair is answered. */
    onRefreshed: null,
    /**
     * Like Struct: a repeat of a consumed refresh token gets the same pair within this window,
     * and after it while that pair is unused (its access token never authenticated and its
     * refresh token never exchanged), up to the cap after the consumption; otherwise replay.
     * Like Struct, a repeat answers `expires_in` reduced by the whole seconds (rounded up)
     * since the pair was issued, never below 0: the stored access token keeps its expiry.
     */
    reuseWindowMs: 60000,
    successorReuseCapMs: 24 * 60 * 60 * 1000,
    /** Access tokens that authenticated a request (marks their pair used). */
    usedAccess: new Set(),
    /**
     * How the next refresh answers lose the renewed pair after consuming the token, one entry
     * per refresh: 'drop' (connection closed) or an HTTP status such as 502.
     */
    loseRefreshAnswers: [],
    /**
     * Agent signup (`struct init`): claim token -> { workspace, claimed, redeemed, codes }.
     * `claimAfterPolls`: the "person" claims once the claim grant has been polled this often.
     */
    claims: new Map(),
    signupStatus: null, // e.g. 404 (signup off) or 429
    claimAfterPolls: 2,
    claimStartStatus: null, // e.g. { status: 409, error: 'claim_in_progress' }
    claimCodeExpiresIn: 600,
  };

  const ACCESS_TTL_SECONDS = 3600;

  function issue(grant) {
    const access = id('at');
    const refresh = id('rt');
    state.access.set(access, grant.id);
    state.accessExpiresAt.set(access, Date.now() + ACCESS_TTL_SECONDS * 1000);
    state.refresh.set(refresh, { grant: grant.id, used: false });
    return {
      access_token: access,
      refresh_token: refresh,
      token_type: 'Bearer',
      expires_in: ACCESS_TTL_SECONDS,
      scope: grant.scope ?? 'read write',
    };
  }

  /** Let `ms` pass for every consumed refresh token and issued access token. */
  function age(ms) {
    for (const entry of state.refresh.values()) if (entry.usedAt) entry.usedAt -= ms;
    for (const [token, expiresAt] of state.accessExpiresAt) {
      state.accessExpiresAt.set(token, expiresAt - ms);
    }
  }

  /** Like Struct, the grant keeps the scope the login asked for (default `read write`). */
  function newGrant(workspace, scope) {
    const grant = { id: id('grant'), workspace, scope: scope || 'read write', revoked: false };
    state.grants.set(grant.id, grant);
    return grant;
  }

  function json(res, status, body, headers = {}) {
    res.writeHead(status, { 'Content-Type': 'application/json', ...headers });
    res.end(JSON.stringify(body));
  }

  function bearerGrant(req) {
    const token = (req.headers.authorization ?? '').replace(/^Bearer /, '');
    if (state.envTokens?.[token]) return { workspace: state.envTokens[token], revoked: false };
    const preclaim = state.preclaimKeys?.[token];
    if (preclaim) {
      // Like Struct, a workspace's temporary key stops working once it is claimed.
      const claimed = [...state.claims.values()].some((c) => c.workspace === preclaim && c.claimed);
      return claimed ? null : { workspace: preclaim, revoked: false, preclaim: true };
    }
    const grantId = state.access.get(token);
    const grant = grantId && state.grants.get(grantId);
    if (!grant || grant.revoked) return null;
    if ((state.accessExpiresAt.get(token) ?? Infinity) <= Date.now()) return null; // expired
    state.usedAccess.add(token);
    return grant;
  }

  const server = http.createServer(async (req, res) => {
    // Decoded whole: a character split across chunks would not survive decoding each one.
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString('utf8');
    const url = new URL(req.url, origin());
    const form = new URLSearchParams(body);
    state.requests.push({
      method: req.method,
      path: url.pathname,
      query: Object.fromEntries(url.searchParams),
      authorization: req.headers.authorization,
      userAgent: req.headers['user-agent'],
      form: Object.fromEntries(form),
      body,
    });

    if (url.pathname === '/.well-known/oauth-authorization-server') {
      return json(res, 200, {
        issuer: origin(),
        token_endpoint: `${origin()}/api/oauth/token`,
        revocation_endpoint: `${origin()}/api/oauth/revoke`,
        ...(state.deviceEnabled
          ? { device_authorization_endpoint: `https://public.example/api/oauth/device/authorize` }
          : {}),
      });
    }
    if (url.pathname === '/.well-known/oauth-protected-resource/mcp') {
      return json(res, 200, { resource: state.mcpResource ?? 'https://public.example/mcp' });
    }
    if (url.pathname === '/api/oauth/authorize') {
      // The "browser" approves immediately for the configured workspace.
      const redirect = new URL(url.searchParams.get('redirect_uri'));
      assert.equal(url.searchParams.get('client_id'), 'struct-cli');
      if (state.deny) {
        redirect.searchParams.set('error', 'access_denied');
      } else {
        const code = id('code');
        state.codes.set(code, {
          challenge: url.searchParams.get('code_challenge'),
          redirectUri: url.searchParams.get('redirect_uri'),
          workspace: state.approve,
          scope: url.searchParams.get('scope'),
        });
        redirect.searchParams.set('code', code);
      }
      redirect.searchParams.set('state', url.searchParams.get('state'));
      res.writeHead(302, { Location: redirect.toString() });
      return res.end();
    }
    if (url.pathname === '/api/oauth/device/authorize' && req.method === 'POST') {
      const deviceCode = id('dc');
      state.deviceCodes.set(deviceCode, {
        workspace: state.approve,
        polls: 0,
        scope: form.get('scope'),
      });
      return json(res, 200, {
        device_code: deviceCode,
        user_code: 'BCDF-GHJK',
        verification_uri: `${origin()}/device`,
        verification_uri_complete: `${origin()}/device?user_code=BCDF-GHJK`,
        expires_in: 600,
        interval: 0.05,
      });
    }
    if (url.pathname === '/api/oauth/token' && req.method === 'POST') {
      if (state.tokenRedirect) {
        res.writeHead(307, { Location: state.tokenRedirect });
        return res.end();
      }
      const grantType = form.get('grant_type');
      if (form.get('client_id') !== 'struct-cli')
        return json(res, 400, { error: 'invalid_client' });
      if (grantType === 'authorization_code') {
        if (state.codeExchangeStatus) {
          return json(res, state.codeExchangeStatus, { error: 'server_error' });
        }
        const code = state.codes.get(form.get('code'));
        state.codes.delete(form.get('code'));
        const verifier = form.get('code_verifier') ?? '';
        if (
          !code ||
          code.redirectUri !== form.get('redirect_uri') ||
          createHash('sha256').update(verifier).digest('base64url') !== code.challenge
        ) {
          return json(res, 400, { error: 'invalid_grant' });
        }
        return json(res, 200, issue(newGrant(code.workspace, code.scope)));
      }
      if (grantType === 'refresh_token') {
        state.refreshCalls += 1;
        if (state.refreshDelayMs) await new Promise((r) => setTimeout(r, state.refreshDelayMs));
        if (state.refreshStatus) return json(res, state.refreshStatus, { error: 'server_error' });
        const entry = state.refresh.get(form.get('refresh_token'));
        const grant = entry && state.grants.get(entry.grant);
        if (!entry || !grant || grant.revoked) return json(res, 400, { error: 'invalid_grant' });
        let pair;
        if (entry.used) {
          const elapsed = Date.now() - entry.usedAt;
          const pairUsed =
            state.usedAccess.has(entry.pair.access_token) ||
            Boolean(state.refresh.get(entry.pair.refresh_token)?.used);
          if (
            elapsed >= state.reuseWindowMs &&
            (pairUsed || elapsed >= state.successorReuseCapMs)
          ) {
            grant.revoked = true; // replay: revoke the whole family, like Struct
            return json(res, 400, { error: 'invalid_grant' });
          }
          // A repeat gets the same pair, with the access token's remaining lifetime.
          pair = {
            ...entry.pair,
            expires_in: Math.min(
              entry.pair.expires_in,
              Math.max(0, entry.pair.expires_in - Math.ceil(elapsed / 1000))
            ),
          };
        } else {
          pair = issue(grant);
          Object.assign(entry, { used: true, usedAt: Date.now(), pair });
        }
        if (state.onRefreshed) await state.onRefreshed(); // the token is consumed; answer next
        const lost = state.loseRefreshAnswers.shift();
        if (lost === 'drop') return req.socket.destroy();
        if (lost) return json(res, lost, { error: 'server_error' });
        return json(res, 200, pair);
      }
      if (grantType === 'urn:workos:agent-auth:grant-type:claim') {
        const claim = state.claims.get(form.get('claim_token'));
        if (!claim || claim.redeemed) return json(res, 400, { error: 'invalid_grant' });
        claim.polls = (claim.polls ?? 0) + 1;
        if (!claim.claimed && claim.codes > 0 && claim.polls >= state.claimAfterPolls) {
          claim.claimed = true;
        }
        if (!claim.claimed) return json(res, 400, { error: 'authorization_pending' });
        claim.redeemed = true;
        return json(res, 200, issue(newGrant(claim.workspace, 'read write admin')));
      }
      if (grantType === 'urn:ietf:params:oauth:grant-type:device_code') {
        const device = state.deviceCodes.get(form.get('device_code'));
        if (!device) return json(res, 400, { error: 'expired_token' });
        device.polls += 1;
        if (state.deny) return json(res, 400, { error: 'access_denied' });
        if (device.polls < 2) return json(res, 400, { error: 'authorization_pending' });
        state.deviceCodes.delete(form.get('device_code'));
        return json(res, 200, issue(newGrant(device.workspace, device.scope)));
      }
      return json(res, 400, { error: 'unsupported_grant_type' });
    }
    if (url.pathname === '/api/oauth/revoke' && req.method === 'POST') {
      if (state.revokeStatus) return json(res, state.revokeStatus, {});
      const token = form.get('token');
      const grantId = state.access.get(token) ?? state.refresh.get(token)?.grant;
      if (grantId && form.get('client_id') === 'struct-cli')
        state.grants.get(grantId).revoked = true;
      res.writeHead(200);
      return res.end();
    }
    if (url.pathname === '/api/agent/identity' && req.method === 'POST') {
      if (state.signupStatus) {
        return json(res, state.signupStatus, { error: 'refused' }, state.signupHeaders);
      }
      const request = body ? JSON.parse(body) : {};
      const workspace = id('t-agent');
      state.workspaces[workspace] = { name: request.name ?? 'Unclaimed workspace' };
      const claimToken = `clm_${workspace}_${randomBytes(8).toString('hex')}`;
      const accessToken = id('at-preclaim');
      state.claims.set(claimToken, { workspace, claimed: false, redeemed: false, codes: 0 });
      state.preclaimKeys = { ...(state.preclaimKeys ?? {}), [accessToken]: workspace };
      const later = (days) => new Date(Date.now() + days * 86400000).toISOString();
      return json(res, 200, {
        registration_id: workspace,
        registration_type: 'anonymous',
        workspace_name: state.workspaces[workspace].name,
        access_token: accessToken,
        token_type: 'Bearer',
        access_token_expires: later(10),
        claim_token: claimToken,
        claim_token_expires: later(10),
        active_until: later(3),
        delete_after: later(10),
      });
    }
    if (url.pathname === '/api/agent/identity/claim' && req.method === 'POST') {
      if (state.claimStartDelayMs)
        await new Promise((resolve) => setTimeout(resolve, state.claimStartDelayMs));
      if (res.destroyed) return;
      const request = JSON.parse(body);
      const claim = state.claims.get(request.claim_token);
      if (!claim || claim.claimed) return json(res, 400, { error: 'invalid_claim_token' });
      if (state.claimStartStatus) {
        const { status, error } = state.claimStartStatus;
        return json(res, status, { error });
      }
      claim.codes += 1;
      claim.email = request.email;
      const userCode = `BCDF-GH${'JKLM'[claim.codes % 4]}${'NPQR'[claim.codes % 4]}`;
      return json(res, 200, {
        user_code: userCode,
        verification_uri: `${origin()}/claim`,
        verification_uri_complete: `${origin()}/claim?user_code=${userCode}`,
        expires_in: state.claimCodeExpiresIn,
        interval: 1,
      });
    }
    if (url.pathname === '/api/me') {
      await state.onMe?.();
      state.meCalls += 1;
      if (state.beforeMe) await state.beforeMe(req);
      if (state.meStatus)
        return json(res, state.meStatus, { detail: state.meDetail ?? 'Fixture refusal' });
      const grant = bearerGrant(req);
      if (!grant) return json(res, 401, { detail: 'Unauthorized' });
      const workspace = { id: grant.workspace, name: state.workspaces[grant.workspace].name };
      return json(res, 200, {
        user: { id: 'user_1', name: 'Agent', email: 'agent@struct.ai' },
        workspace,
        role: grant.workspace === 't-acme' ? 'admin' : 'member',
        isSuperAdmin: false,
        permission: 'admin',
        memberships: [
          { workspaceId: workspace.id, name: workspace.name, role: 'admin', current: true },
        ],
        featureFlags: state.featureFlags ?? [],
        // Like the server, observability is reported both ways; a test can set it alone.
        observabilityEnabled:
          state.observabilityEnabled ?? (state.featureFlags ?? []).includes('observability'),
        entitlements: {},
        activation: state.activation ?? {
          activated: true,
          setupCallBooked: false,
          bookingUrl: 'https://cal.example',
        },
        connectionsAccess: state.connectionsAccess ?? {
          restrictedToAdmins: false,
          canManage: true,
        },
      });
    }
    const artifactPath = /^\/api\/artifacts(?:\/([^/]+)(\/versions|\/pdf)?)?$/.exec(url.pathname);
    if (artifactPath) {
      const grant = bearerGrant(req);
      if (!grant) return json(res, 401, { detail: 'Unauthorized' });
      // A test's hook, run before the read is answered (for example another terminal acting).
      if (state.beforeArtifactRead) await state.beforeArtifactRead({ method: req.method, grant });
      if (state.artifactDelayMs) await new Promise((r) => setTimeout(r, state.artifactDelayMs));
      if (state.artifactStatus)
        return json(res, state.artifactStatus, state.artifactBody ?? { detail: 'Fixture refusal' });
      const [, artifactId, action] = artifactPath;
      const visible = state.artifacts.filter((item) => item.workspace === grant.workspace);
      /** The report as the API returns it: without the fixture's workspace and version list. */
      const fields = (artifact) =>
        Object.fromEntries(
          Object.entries(artifact).filter(
            ([key]) => !['workspace', 'versions', 'creationKey'].includes(key)
          )
        );
      const summary = ({ versions, ...item }) => ({
        ...fields(item),
        title: versions.at(-1).title,
        latestVersion: versions.length,
        authorUserId: versions.at(-1).authorUserId,
        authorAgentId: versions.at(-1).authorAgentId,
        url: `${origin()}/artifacts/${item.id}`,
      });
      if (!artifactId && req.method === 'GET') {
        if (url.searchParams.get('cursor') === 'forged')
          return json(res, 422, { detail: 'Invalid cursor' });
        const limit = Number(url.searchParams.get('limit') ?? 25);
        const start = url.searchParams.get('cursor') ? Number(url.searchParams.get('cursor')) : 0;
        const page = visible.slice(start, start + limit);
        return json(res, 200, {
          artifacts: page.map(summary),
          nextCursor: start + limit < visible.length ? String(start + limit) : null,
        });
      }
      /** The report as `createArtifact` and `appendArtifactVersion` answer it: its latest version. */
      const saved = (item) => ({
        ...fields(item),
        url: `${origin()}/artifacts/${item.id}`,
        version: { ...item.versions.at(-1), version: item.versions.length, attachments: [] },
      });
      const newVersion = (request, basedOn) => ({
        title: request.title,
        markdown: request.markdown,
        authorUserId: grant.user ?? 'user_1',
        authorAgentId: null,
        basedOnVersion: basedOn,
        createdAt: '2026-10-03T08:00:00Z',
      });
      /**
       * A stored write's answer, or another in its place (`artifactLostAfterWrite`): a status
       * answers with a proxy's page, `{ status, detail }` with that JSON detail.
       */
      const answerWrite = (item) => {
        const lost = state.artifactLostAfterWrite;
        if (!lost) return json(res, 201, saved(item));
        if (typeof lost === 'object') return json(res, lost.status, { detail: lost.detail });
        res.writeHead(lost, { 'Content-Type': 'text/html' });
        return res.end('<html>Bad gateway</html>');
      };
      if (!artifactId && req.method === 'POST') {
        const request = JSON.parse(body);
        state.artifactWrites.push({ action: 'create', body: request });
        const replay = visible.find((item) => item.creationKey === request.idempotencyKey);
        if (replay) return json(res, 201, saved(replay));
        const created = {
          id: `n${String(state.artifacts.length).padStart(31, '0')}`,
          workspace: grant.workspace,
          kind: request.kind ?? 'investigation',
          visibility: request.visibility ?? 'team',
          ownerUserId: grant.user ?? 'user_1',
          ownerAgentId: null,
          createdAt: '2026-10-03T08:00:00Z',
          updatedAt: '2026-10-03T08:00:00Z',
          creationKey: request.idempotencyKey,
          versions: [newVersion(request, null)],
        };
        state.artifacts.push(created);
        return answerWrite(created);
      }
      const artifact = visible.find((item) => item.id === artifactId);
      if (artifact && action === '/versions' && req.method === 'POST') {
        const request = JSON.parse(body);
        state.artifactWrites.push({ action: 'append', id: artifactId, body: request });
        // ArtifactService's audience guard, checked before the version: a report shared from
        // private needs expectedVisibility "team", and a given one must still be the report's.
        const given = request.expectedVisibility ?? null;
        if (
          (given !== null && given !== artifact.visibility) ||
          (artifact.sharedFromVersion != null && given !== 'team')
        ) {
          return json(res, 409, {
            detail: 'The audience changed. Read the document and confirm a team-visible edit',
          });
        }
        if (request.expectedVersion !== artifact.versions.length) {
          return json(res, 409, {
            detail: 'The artifact changed. Read the latest version before writing again',
          });
        }
        artifact.versions.push(newVersion(request, artifact.versions.length));
        return answerWrite(artifact);
      }
      const requested = url.searchParams.get('version');
      const versionIndex = requested ? Number(requested) - 1 : artifact?.versions.length - 1;
      const version = artifact?.versions[versionIndex];
      if (!artifact || !version) return json(res, 404, { detail: 'Artifact not found' });
      if (!action && req.method === 'GET') {
        const item = fields(artifact);
        return json(res, 200, {
          ...item,
          url: `${origin()}/artifacts/${item.id}`,
          version: {
            ...version,
            version: versionIndex + 1,
            attachments: version.attachments ?? [],
          },
        });
      }
      if (action === '/versions' && req.method === 'GET') {
        const before = Number(url.searchParams.get('before') ?? artifact.versions.length + 1);
        const limit = Number(url.searchParams.get('limit') ?? 25);
        const older = artifact.versions
          .map((item, index) => ({
            version: index + 1,
            title: item.title,
            authorUserId: item.authorUserId,
            authorAgentId: item.authorAgentId,
            basedOnVersion: index ? index : null,
            createdAt: item.createdAt,
          }))
          .filter((item) => item.version < before)
          .reverse();
        return json(res, 200, { versions: older.slice(0, limit), hasMore: older.length > limit });
      }
      if (action === '/pdf' && req.method === 'POST') {
        const request = JSON.parse(body);
        state.pdfBodies.push(request);
        // build_artifact_pdf's contract: one diagram entry per drawable ```mermaid block, or
        // omitDiagrams with no entries.
        const drawable = (version.markdown.match(/^```mermaid$/gm) ?? []).length;
        const supplied = request.diagrams ?? [];
        if (request.omitDiagrams && supplied.length)
          return json(res, 422, { detail: [{ msg: 'Send diagrams or omitDiagrams, not both' }] });
        if (!request.omitDiagrams && supplied.length !== drawable)
          return json(res, 422, { detail: 'The diagram images do not match this report' });
        res.writeHead(200, { 'Content-Type': 'application/pdf' });
        return res.end(Buffer.from(`%PDF-1.7 ${version.title}`));
      }
    }
    if (url.pathname === '/api/tenant/me') {
      const grant = bearerGrant(req);
      if (!grant) return json(res, 401, {});
      return json(res, 200, { id: grant.workspace });
    }
    if (state.blob && url.pathname.startsWith('/blob/')) {
      // A signed storage link (attachment downloads): bytes, and whatever credentials it got.
      state.blobRequests.push({ path: url.pathname, authorization: req.headers.authorization });
      res.writeHead(state.blob.status ?? 200, { 'Content-Type': 'application/octet-stream' });
      if (state.blob.stallAfter !== undefined) {
        // A transfer that stalls part way: some bytes, then nothing (the connection stays open).
        return res.write((state.blob.bytes ?? Buffer.alloc(0)).subarray(0, state.blob.stallAfter));
      }
      if (state.blob.breakAfter !== undefined) {
        // A transfer cut off part way: some bytes, then the connection drops.
        res.write((state.blob.bytes ?? Buffer.alloc(0)).subarray(0, state.blob.breakAfter));
        return setTimeout(() => req.socket.destroy(), 20);
      }
      return res.end(state.blob.bytes ?? Buffer.alloc(0));
    }
    if (state.api && url.pathname.startsWith('/api/')) {
      // Typed API routes a test defines: ({ method, path, query, body, grant }) => { status, body, headers } | undefined.
      // `{ drop: true }` closes the connection without an answer (a change Struct may have saved).
      // `{ raw: '…' }` answers exactly that JSON text, for numbers JSON.stringify can't write (1.0, -0.0).
      const isJson = (req.headers['content-type'] ?? '').includes('application/json');
      const handled = await state.api({
        method: req.method,
        path: url.pathname,
        rawPath: req.url.split('?')[0],
        query: url.searchParams,
        body: isJson && body ? JSON.parse(body) : undefined,
        feedbackSource: req.headers['struct-feedback-source'],
        grant: bearerGrant(req),
      });
      if (handled?.drop) return req.socket.destroy();
      if (handled?.raw !== undefined) {
        res.writeHead(handled.status ?? 200, {
          'Content-Type': 'application/json',
          ...handled.headers,
        });
        return res.end(handled.raw);
      }
      if (handled) return json(res, handled.status ?? 200, handled.body, handled.headers);
    }
    json(res, 404, { error: 'not_found' });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  function origin() {
    return `http://127.0.0.1:${server.address().port}`;
  }
  return {
    state,
    origin,
    age,
    activeGrants: () => [...state.grants.values()].filter((g) => !g.revoked),
    close: async () => {
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}

export async function tempHome() {
  return realpath(await mkdtemp(path.join(os.tmpdir(), 'struct-cli-test-')));
}

export async function removeHome(home) {
  await rm(home, { recursive: true, force: true });
}

/**
 * Start the built CLI. `onLine(line, child)` sees each stdout line as it
 * arrives (for acting on waiting_for_human events). `keepStdinOpen` writes `stdin` and never
 * closes the pipe, as a writer that keeps going would.
 */
export function startCli(
  args,
  {
    home,
    server,
    env = {},
    stdin = '',
    onLine,
    cwd,
    keepStdinOpen = false,
    holdStdout = false,
    selfHosted = false,
    ipc = false,
  } = {}
) {
  const childEnv = {
    ...process.env,
    HOME: home,
    STRUCT_API_URL: server,
    STRUCT_MODE: selfHosted ? 'self-hosted' : 'cloud',
    STRUCT_TOKEN_MODE: selfHosted ? 'self-hosted' : 'cloud',
    STRUCT_TOKEN_ORIGIN: server,
    NO_PROXY: '127.0.0.1,localhost',
    NO_COLOR: '1',
  };
  for (const name of [
    'STRUCT_PROMPT_DISABLED',
    'STRUCT_TOKEN',
    'STRUCT_OBSERVABILITY_API_URL',
    // Google Cloud's own variables, which a developer machine or CI runner may set.
    'GOOGLE_APPLICATION_CREDENTIALS',
    'GOOGLE_CLOUD_PROJECT',
    'GCP_SERVICE_ACCOUNT_KEY',
    'CURSOR_API_KEY',
    'DEVIN_API_KEY',
    'SSH_CONNECTION',
    'SSH_TTY',
    'DISPLAY',
    'WAYLAND_DISPLAY',
    'DESKTOP_SESSION',
    'KDE_FULL_SESSION',
    'GNOME_DESKTOP_SESSION_ID',
    'MATE_DESKTOP_SESSION_ID',
  ]) {
    delete childEnv[name];
  }
  // xdg-open (the browser opener on Linux) uses $BROWSER only when it detects no desktop
  // and finds no registered http handler. CI runners register one (Google Chrome's desktop
  // file), which would be launched instead of a test's $BROWSER, so the desktop is generic
  // and the XDG config and data directories are an empty directory inside the test home.
  const xdg = path.join(home, '.xdg-empty');
  Object.assign(childEnv, {
    XDG_CURRENT_DESKTOP: 'X-Generic',
    XDG_DATA_HOME: xdg,
    XDG_DATA_DIRS: xdg,
    XDG_CONFIG_HOME: xdg,
    XDG_CONFIG_DIRS: xdg,
  });
  // macOS has no display variable: keep process fixtures headless there too.
  // Linux-only opener tests explicitly supply their own fake browser.
  if (process.platform === 'darwin') childEnv.SSH_CONNECTION = '127.0.0.1 1 127.0.0.1 22';
  Object.assign(childEnv, env);
  for (const [name, value] of Object.entries(env)) if (value === undefined) delete childEnv[name];
  const bin = process.env.STRUCT_TEST_BIN;
  const child = spawn(bin || process.execPath, bin ? args : [cli, ...args], {
    cwd: cwd ?? home,
    env: childEnv,
    stdio: ['pipe', 'pipe', 'pipe', ...(ipc ? ['ipc'] : [])],
  });
  if (keepStdinOpen) {
    // The CLI may stop reading and exit while this is still being written.
    child.stdin.on('error', () => undefined);
    child.stdin.write(stdin);
  } else {
    child.stdin.end(stdin);
  }
  let stdout = '';
  let stderr = '';
  let pending = '';
  // `holdStdout`: read nothing until `release()`, as a reader that stops for a while (backpressure).
  const read = () =>
    child.stdout.on('data', (chunk) => {
      stdout += chunk;
      pending += chunk;
      let index;
      while ((index = pending.indexOf('\n')) >= 0) {
        const line = pending.slice(0, index);
        pending = pending.slice(index + 1);
        if (onLine) void onLine(line, child);
      }
    });
  if (holdStdout) child.stdout.pause();
  else read();
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const timer = setTimeout(() => child.kill('SIGKILL'), 20000);
  const done = once(child, 'close').then(([code, signal]) => {
    clearTimeout(timer);
    assert.equal(signal, null, `CLI must exit on its own (stderr: ${stderr})`);
    return { code, stdout, stderr, lines: stdout.split('\n').filter(Boolean) };
  });
  return { child, done, release: () => read().resume() };
}

export function runCli(args, options) {
  return startCli(args, options).done;
}

/** Act as the person's browser: follow the authorize link to the CLI's loopback callback. */
export async function approveInBrowser(url) {
  const authorize = await fetch(url, { redirect: 'manual' });
  assert.equal(authorize.status, 302);
  const callback = await fetch(authorize.headers.get('location'));
  return { status: callback.status, body: await callback.text() };
}

/**
 * Run `struct login --json` and approve each browser link it prints (as the person would).
 * `callbacks` are the pages the browser was shown, in order.
 */
export async function loginApproving(args, options) {
  const pages = [];
  const output = await startCli(
    ['login', ...args, ...(args.includes('--json') ? [] : ['--json'])],
    {
      ...options,
      onLine: (line) => {
        const event = JSON.parse(line);
        if (event.status === 'waiting_for_human' && event.method === 'browser') {
          pages.push(approveInBrowser(event.url));
        }
      },
    }
  ).done;
  // The page arrives as login ends, so it may still be in flight when the CLI exits.
  return { ...output, callbacks: await Promise.all(pages) };
}
