/** `struct phone-numbers` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const DANA = '+14155550100';

function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.path}`];
    return handler ? handler(request) : undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  struct.state.featureFlags = ['observability'];
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('add texts a code and says how to verify; verify sends the number and code', async () => {
  const bodies = [];
  routes({
    'POST /api/me/phone-numbers/verification': ({ body }) => {
      bodies.push(['add', body]);
      return { status: 202, body: { phoneNumber: DANA, status: 'pending' } };
    },
    'POST /api/me/phone-numbers/verification/check': ({ body }) => {
      bodies.push(['verify', body]);
      return {
        body: { phoneNumber: DANA, verifiedAt: '2026-11-03T18:00:00Z', optedOut: false },
      };
    },
  });

  // Struct answers with the E.164 form of what was typed.
  const added = await run(['phone-numbers', 'add', ' +1 415 555 0100 '], { json: false });
  assert.equal(added.code, 0);
  assert.equal(
    added.stdout.trim(),
    `Code sent to ${DANA}. Run: struct --mode cloud --server ${struct.origin()} phone-numbers verify ${DANA} --code <code>`
  );
  const verified = await run(['phone-numbers', 'verify', DANA, '--code', ' 123456 ']);
  assert.equal(verified.code, 0);
  assert.equal(verified.lines.length, 1);
  assert.deepEqual(verified.data, {
    phoneNumber: DANA,
    verifiedAt: '2026-11-03T18:00:00Z',
    optedOut: false,
  });
  const noCode = await run(['phone-numbers', 'verify', DANA]);
  assert.equal(noCode.code, 2);

  assert.deepEqual(bodies, [
    ['add', { phoneNumber: '+1 415 555 0100' }],
    ['verify', { phoneNumber: DANA, code: '123456' }],
  ]);
});

test('list shows your numbers; --workspace shows every verified number with its owners', async () => {
  routes({
    'GET /api/me/phone-numbers': () => ({
      body: {
        phoneNumbers: [
          { phoneNumber: DANA, verifiedAt: '2026-11-03T18:00:00Z', optedOut: false },
          { phoneNumber: '+14155550199', verifiedAt: '2026-11-01T09:30:00Z', optedOut: true },
        ],
      },
    }),
    'GET /api/notification-groups/phone-numbers': () => ({
      body: {
        phoneNumbers: [
          {
            phoneNumber: DANA,
            owners: ['dana@acme.dev', 'sam@acme.dev'],
            optedOut: false,
            verifiedAt: '2026-11-03T18:00:00Z',
          },
        ],
      },
    }),
  });

  const mine = await run(['phone-numbers', 'list'], { json: false });
  assert.equal(mine.code, 0);
  assert.deepEqual(mine.stdout.trim().split('\n'), [
    'NUMBER        VERIFIED    STATUS',
    `${DANA}  2026-11-03  active`,
    '+14155550199  2026-11-01  opted out',
  ]);
  assert.match(mine.stderr, /replied STOP/);

  const workspace = await run(['phone-numbers', 'list', '--workspace'], { json: false });
  assert.deepEqual(workspace.stdout.trim().split('\n'), [
    'NUMBER        OWNERS                       VERIFIED    STATUS',
    `${DANA}  dana@acme.dev, sam@acme.dev  2026-11-03  active`,
  ]);

  const json = await run(['phone-numbers', 'list', '--workspace']);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(json.data.phoneNumbers[0].owners, ['dana@acme.dev', 'sam@acme.dev']);
});

test('remove sends the number encoded in the path; one that is not yours is named', async () => {
  const encoded = `/api/me/phone-numbers/${encodeURIComponent(DANA)}`;
  routes({
    [`DELETE ${encoded}`]: () => ({ body: { deleted: true } }),
    'DELETE /api/me/phone-numbers/%2B14155550142': () => ({
      status: 404,
      body: { detail: 'Phone number not found' },
    }),
  });

  const removed = await run(['phone-numbers', 'remove', DANA]);
  assert.equal(removed.code, 0);
  assert.deepEqual(removed.data, { deleted: true, phoneNumber: DANA });
  assert.equal(calls[0].rawPath, '/api/me/phone-numbers/%2B14155550100');

  const missing = await run(['phone-numbers', 'remove', '+14155550142']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'phone_number_not_found');
  assert.match(missing.data.error.message, /\+14155550142 is not one of your phone numbers/);
});

test("Struct's typed refusals keep their code and message", async () => {
  routes({
    'POST /api/me/phone-numbers/verification': () => ({
      status: 503,
      body: {
        detail: {
          code: 'sms_not_configured',
          message: "Struct can't send texts on this server yet.",
        },
      },
    }),
    'POST /api/me/phone-numbers/verification/check': () => ({
      status: 400,
      body: { detail: { code: 'code_invalid', message: 'That code is wrong or expired.' } },
    }),
  });

  const json = await run(['phone-numbers', 'add', DANA]);
  assert.equal(json.code, 1);
  assert.deepEqual(json.data.error, {
    code: 'sms_not_configured',
    message: "Struct can't send texts on this server yet.",
  });
  const text = await run(['phone-numbers', 'verify', DANA, '--code', '000000'], { json: false });
  assert.equal(text.code, 1);
  assert.equal(text.stdout, '');
  assert.match(text.stderr, /That code is wrong or expired\./);
});

const SAM = '+14155550199';
const PENDING_ID = '5f0c7a6e-2b1d-4c8e-9a3f-1d2e3f4a5b6c';
const LINK = `https://app.struct.test/phone-numbers/verify/${PENDING_ID}?org=org_acme`;
const PENDING = {
  id: PENDING_ID,
  phoneNumber: SAM,
  member: 'sam@acme.dev',
  memberUserId: 'user_sam',
  addedBy: 'dana@acme.dev',
  expiresAt: '2026-12-16T01:00:00Z',
  link: LINK,
};

test("add --for adds a member's number and prints the link they verify it from", async () => {
  const bodies = [];
  routes({
    'POST /api/pending-phone-numbers': ({ body }) => {
      bodies.push(body);
      return body.member === 'sam@acme.dev'
        ? {
            body: { status: 'pending', phoneNumber: SAM, member: 'sam@acme.dev', pending: PENDING },
          }
        : {
            body: {
              status: 'already_verified',
              phoneNumber: SAM,
              member: 'bea@acme.dev',
              pending: null,
            },
          };
    },
  });

  const added = await run(
    ['phone-numbers', 'add', ' +1 415 555 0199 ', '--for', ' sam@acme.dev '],
    {
      json: false,
    }
  );
  assert.equal(added.code, 0);
  assert.deepEqual(added.stdout.trim().split('\n'), [
    `${SAM} waits for sam@acme.dev to verify it. Send them this link; it works only for them, until 2026-12-16:`,
    LINK,
  ]);
  const json = await run(['phone-numbers', 'add', SAM, '--for', 'sam@acme.dev']);
  assert.equal(json.lines.length, 1);
  assert.equal(json.data.pending.link, LINK);
  const verified = await run(['phone-numbers', 'add', SAM, '--for', 'bea@acme.dev'], {
    json: false,
  });
  assert.equal(
    verified.stdout.trim(),
    `bea@acme.dev already verified ${SAM}. Notification groups can text it.`
  );

  assert.deepEqual(bodies[0], { member: 'sam@acme.dev', phoneNumber: '+1 415 555 0199' });
  // A member's number is never texted from here.
  assert.ok(!calls.some((request) => request.path.startsWith('/api/me/phone-numbers')));
});

test('pending lists the numbers members have yet to verify; cancel ends one by its id', async () => {
  routes({
    'GET /api/pending-phone-numbers': () => ({ body: { pendingPhoneNumbers: [PENDING] } }),
    [`DELETE /api/pending-phone-numbers/${PENDING_ID}`]: () => ({ body: { deleted: true } }),
  });

  const listed = await run(['phone-numbers', 'pending'], { json: false });
  assert.equal(listed.code, 0);
  assert.deepEqual(listed.stdout.trim().split('\n'), [
    'ID                                    NUMBER        MEMBER        ADDED BY       EXPIRES',
    `${PENDING_ID}  ${SAM}  sam@acme.dev  dana@acme.dev  2026-12-16`,
  ]);
  const json = await run(['phone-numbers', 'pending']);
  assert.equal(json.data.pendingPhoneNumbers[0].link, LINK);

  const cancelled = await run(['phone-numbers', 'cancel', PENDING_ID]);
  assert.equal(cancelled.code, 0);
  assert.deepEqual(cancelled.data, { deleted: true, id: PENDING_ID });
});

test("a member's refusal keeps the server's code: only admins add numbers for others", async () => {
  routes({
    'POST /api/pending-phone-numbers': () => ({
      status: 403,
      body: { detail: { code: 'admin_required', message: 'Only workspace admins can do this.' } },
    }),
    'GET /api/pending-phone-numbers': () => ({
      status: 403,
      body: { detail: { code: 'admin_required', message: 'Only workspace admins can do this.' } },
    }),
  });

  const added = await run(['phone-numbers', 'add', SAM, '--for', 'bea@acme.dev']);
  assert.equal(added.code, 1);
  assert.deepEqual(added.data.error, {
    code: 'admin_required',
    message: 'Only workspace admins can do this.',
  });
  const listed = await run(['phone-numbers', 'pending']);
  assert.equal(listed.data.error.code, 'admin_required');
});
