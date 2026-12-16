import assert from 'node:assert/strict';
import { mkdtemp, rm, stat } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import axios from 'axios';
import { API_CONFIG } from '../dist/constants.js';
import { ProfileStore, currentOrigin } from '../dist/config/profiles.js';
import { referencedSkillShowCommand } from '../dist/commands/skill-sources.js';

const REF = 'struct:44444444-4444-4444-4444-444444444444';

for (const renewalWait of [22000, 45000]) {
  test(`export deadline includes ${renewalWait}ms of credential renewal and rejects late data`, async (t) => {
    const home = await mkdtemp(path.join(os.tmpdir(), 'struct-export-deadline-'));
    t.after(() => rm(home, { recursive: true, force: true }));
    t.mock.method(os, 'homedir', () => home);
    const originalOrigin = API_CONFIG.BASE_URL;
    API_CONFIG.BASE_URL = 'http://127.0.0.1:1';
    t.after(() => {
      API_CONFIG.BASE_URL = originalOrigin;
    });
    const originalToken = process.env.STRUCT_TOKEN;
    delete process.env.STRUCT_TOKEN;
    t.after(() => {
      if (originalToken === undefined) delete process.env.STRUCT_TOKEN;
      else process.env.STRUCT_TOKEN = originalToken;
    });
    let now = Date.now(),
      reads = 0,
      renewals = 0;
    t.mock.method(Date, 'now', () => now);
    const store = new ProfileStore();
    await store.save({
      version: 2,
      serverOrigin: currentOrigin(),
      workspace: { id: 't-acme', name: 'Acme' },
      source: 'oauth',
      accessToken: 'old-access',
      refreshToken: 'old-refresh',
      expiresAt: now + 550000,
      loginId: 'login-1',
      savedAt: now,
    });
    await store.select('t-acme');
    // Model time waiting for the refresh lock. Still acquire/release the real lock and
    // persist the refreshed credentials through the normal credential implementation.
    const withLock = ProfileStore.prototype.withLock;
    t.mock.method(ProfileStore.prototype, 'withLock', function (...args) {
      now += renewalWait;
      return withLock.apply(this, args);
    });
    const timeouts = [];
    const oldAdapter = axios.defaults.adapter;
    t.after(() => {
      axios.defaults.adapter = oldAdapter;
    });
    axios.defaults.adapter = async (config) => {
      let data;
      if (config.method === 'post') {
        assert.match(config.url, /\/oauth\/token$/);
        renewals += 1;
        data = {
          access_token: 'new-access',
          refresh_token: 'new-refresh',
          expires_in: 3600,
          token_type: 'Bearer',
        };
      } else {
        assert.equal(config.url, `/skills/${REF}`);
        reads += 1;
        timeouts.push(config.timeout);
        now += 37000;
        data = {
          ref: REF,
          markdownBody: 'x'.repeat(reads === 8 ? 30000 : 60000),
          revision: 'same',
          complete: reads === 8,
          nextOffset: reads === 8 ? null : reads * 60000,
        };
      }
      return { data, status: 200, statusText: 'OK', headers: {}, config };
    };
    const output = [];
    t.mock.method(process.stdout, 'write', (value) => {
      output.push(value);
      return true;
    });
    await assert.rejects(referencedSkillShowCommand(REF, { markdown: true }), {
      code: 'skill_export_incomplete',
    });
    assert.equal(output.join(''), '');
    assert.equal(renewals, 1);
    assert.equal(reads, renewalWait === 22000 ? 8 : 7);
    if (reads === 8) assert.equal(timeouts.at(-1), 19000);
    const saved = await store.loadLogin('t-acme');
    assert.equal(saved.state.kind, 'active');
    assert.equal(saved.profile.refreshToken, 'new-refresh');
    await assert.rejects(stat(store.profilePath('t-acme').replace(/\.json$/, '.lock')), {
      code: 'ENOENT',
    });
  });
}
