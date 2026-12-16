import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, test } from 'node:test';
import { Window } from 'happy-dom';

const script = readFileSync(
  new URL('../docs/audience.js', import.meta.url),
  'utf8'
);
const css = readFileSync(
  new URL('../docs/audience.css', import.meta.url),
  'utf8'
);
const fixture = `
<header id="header"><div><div class="eyebrow">Get started</div><div><h1 id="page-title">Quickstart</h1></div></div></header>
<nav><a href="#human-step">Human step</a><a href="#agent-step">Agent step</a><a href="#shared-step">Shared step</a></nav>
<div class="struct-human-content"><h2 id="human-step">Claim</h2>
<div class="struct-setup-prompt">
<div class="struct-prompt-toolbar"><span>Setup prompt</span><div class="struct-prompt-actions"><button type="button" class="struct-prompt-view-agent" data-struct-view-agent><svg data-audience-icon="agents" aria-hidden="true"></svg><span>View as agent</span></button><button type="button" data-struct-copy-prompt>Copy prompt</button></div></div>
<pre class="struct-prompt-text"><code>Set up Struct. Read https://docs.struct.ai/quickstart.md. Verify the result.</code></pre>
<button type="button" class="struct-prompt-expand" aria-expanded="false"><span class="struct-prompt-expand-label">Show full prompt</span><svg class="struct-prompt-chevron" aria-hidden="true"></svg></button>
<span class="struct-prompt-status" role="status" aria-live="polite"></span>
</div></div>
<div class="struct-agent-content"><h2 id="agent-step">Prerequisites</h2><span data-as="p">Use <strong>2.5.0</strong> and read <a href="/reference/cli-auth">Authentication</a>.</span><div language="shellscript"><pre><code>struct whoami --json</code></pre></div><blockquote><p>Ask for approval.</p></blockquote></div>
<h2 id="shared-step">Security</h2>`;

// Close every window at the end, so a failed assertion reports instead of hanging the run.
const windows = new Set();
function openWindow(options) {
  const window = new Window(options);
  windows.add(window);
  return window;
}
after(() => Promise.all([...windows].map((window) => window.happyDOM.close())));

function page(url = 'https://docs.struct.ai/quickstart', stored) {
  const window = openWindow({ url });
  window.document.head.innerHTML = `<style>${css}</style>`;
  window.document.body.innerHTML = fixture;
  if (stored) window.localStorage.setItem('struct-docs-audience', stored);
  window.eval(script);
  return window;
}
async function check(window, audience) {
  const { document } = window;
  assert.equal(document.documentElement.dataset.structAudience, audience);
  // Evaluate current markup in a fresh style context: Happy DOM otherwise caches
  // ancestor attribute selectors across dataset changes. No script is replayed.
  const styles = openWindow();
  styles.document.write(document.documentElement.outerHTML);
  const hiddenClass = audience === 'agents' ? 'struct-human-content' : 'struct-agent-content';
  const visibleClass = audience === 'agents' ? 'struct-agent-content' : 'struct-human-content';
  assert.equal(
    styles.getComputedStyle(styles.document.querySelector(`.${hiddenClass}`)).display,
    'none'
  );
  assert.notEqual(
    styles.getComputedStyle(styles.document.querySelector(`.${visibleClass}`)).display,
    'none'
  );
  await styles.happyDOM.close();
  assert.equal(
    document
      .querySelector(`[data-struct-audience-option="${audience}"]`)
      .getAttribute('aria-pressed'),
    'true'
  );
  assert.equal(
    document.querySelector('a[href="#shared-step"]').hasAttribute('data-struct-hidden-toc'),
    false
  );
  assert.equal(
    document
      .querySelector(`a[href="#${audience === 'agents' ? 'human' : 'agent'}-step"]`)
      .getAttribute('data-struct-hidden-toc'),
    'true'
  );
}

test('switch changes the visible guide, contents links and persisted preference', async () => {
  const window = page();
  await check(window, 'humans');
  window.document.querySelector('[data-struct-audience-option="agents"]').click();
  await check(window, 'agents');
  assert.equal(window.localStorage.getItem('struct-docs-audience'), 'agents');
  assert.equal(new URL(window.location.href).searchParams.get('audience'), 'agents');
  await window.happyDOM.close();
});

test('the floating switch stays outside the header and selecting the active view is stable', async () => {
  const window = page('https://docs.struct.ai/quickstart?audience=agents#struct-docs-audience');
  const dock = window.document.getElementById('struct-audience-dock');
  assert.equal(dock.parentElement, window.document.body);
  assert.equal(dock.getAttribute('aria-label'), 'Reading audience');
  assert.equal(dock.querySelector('svg'), null);
  assert.deepEqual(
    [...dock.querySelectorAll('button')].map((button) => button.textContent),
    ['HUMAN', 'AGENT']
  );
  assert.equal(window.document.querySelector('#header button'), null);
  assert.equal(window.location.hash, '');
  window.document.querySelector('[data-struct-audience-option="agents"]').click();
  await check(window, 'agents');
  window.document
    .querySelector('[data-struct-audience-option="humans"]')
    .dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
  await check(window, 'humans');
  window.dispatchEvent(new window.CustomEvent('mintlify:navigate'));
  window.dispatchEvent(new window.CustomEvent('mintlify:navigate'));
  assert.equal(window.document.querySelectorAll('#struct-audience-dock').length, 1);
  await window.happyDOM.close();
});

test('direct agent links override a saved human preference and persist across navigation', async () => {
  const window = page('https://docs.struct.ai/quickstart?audience=agents#agent-step', 'humans');
  await check(window, 'agents');
  window.history.pushState({}, '', '/integrations/slack');
  window.document.body.innerHTML = fixture;
  window.dispatchEvent(
    new window.CustomEvent('mintlify:navigate', { detail: { path: '/integrations/slack' } })
  );
  await check(window, 'agents');
  assert.equal(window.localStorage.getItem('struct-docs-audience'), 'agents');
  assert.equal(window.location.pathname, '/integrations/slack');
  assert.equal(new URL(window.location.href).searchParams.get('audience'), 'agents');
  await window.happyDOM.close();
});

test('URL updates notify the app router instead of impersonating an internal history write', async () => {
  const window = openWindow({ url: 'https://docs.struct.ai/quickstart' });
  window.document.body.innerHTML = fixture;
  const replace = window.history.replaceState.bind(window.history);
  replace({ __NA: true }, '', window.location.href);
  let routerUrl = window.location.href;
  // Next's shipped history wrapper treats __NA/_N writes as internal. Public
  // history writes update its canonical URL so a later render cannot revert it.
  window.history.replaceState = (state, title, url) => {
    if (!state?.__NA && !state?._N) routerUrl = new URL(url, window.location.href).href;
    replace({ ...state, __NA: true }, title, url);
  };
  window.eval(script);
  window.document.querySelector('[data-struct-audience-option="agents"]').click();
  assert.equal(new URL(routerUrl).searchParams.get('audience'), 'agents');
  replace({ __NA: true }, '', routerUrl);
  assert.equal(new URL(window.location.href).searchParams.get('audience'), 'agents');
  await window.happyDOM.close();
});

test('native audience buttons preserve path, unrelated query and fragment', async () => {
  const window = page('https://docs.struct.ai/quickstart?from=docs#shared-step');
  const button = window.document.querySelector('[data-struct-audience-option="agents"]');
  assert.equal(button.tagName, 'BUTTON');
  assert.equal(button.type, 'button');
  button.click();
  await check(window, 'agents');
  assert.equal(window.location.pathname, '/quickstart');
  assert.equal(new URL(window.location.href).searchParams.get('from'), 'docs');
  assert.equal(window.location.hash, '#shared-step');
  await window.happyDOM.close();
});

test('storage failures do not prevent switching or navigation', async () => {
  const window = openWindow({ url: 'https://docs.struct.ai/quickstart' });
  window.document.head.innerHTML = `<style>${css}</style>`;
  window.document.body.innerHTML = fixture;
  Object.defineProperty(window, 'localStorage', {
    get() {
      throw new Error('Storage denied');
    },
  });
  window.eval(script);
  await check(window, 'humans');
  window.document.querySelector('[data-struct-audience-option="agents"]').click();
  window.dispatchEvent(new window.CustomEvent('mintlify:navigate'));
  await check(window, 'agents');
  await window.happyDOM.close();
});

test('a preference change in another tab updates the current guide', async () => {
  const window = page();
  window.dispatchEvent(
    new window.StorageEvent('storage', { key: 'struct-docs-audience', newValue: 'agents' })
  );
  await check(window, 'agents');
  await window.happyDOM.close();
});

test('each prompt card selects the agent view without adding a header control', async () => {
  const window = page();
  assert.equal(window.document.querySelector('#header button'), null);
  const button = window.document.querySelector('.struct-prompt-actions [data-struct-view-agent]');
  assert.ok(button.parentElement.querySelector('[data-struct-copy-prompt]'));
  button
    .querySelector('svg')
    .dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
  await check(window, 'agents');
  assert.equal(window.location.search, '?audience=agents');
  assert.ok(
    window.document.activeElement ===
      window.document.querySelector('[data-struct-audience-option="agents"]'),
    'focus moves to the AGENT switch when the card hides'
  );
  button.click();
  await check(window, 'agents');
  window.document.querySelector('[data-struct-audience-option="humans"]').click();
  await check(window, 'humans');
  window.history.pushState({}, '', '/integrations/sentry');
  window.document.body.innerHTML = fixture;
  window.dispatchEvent(new window.CustomEvent('mintlify:navigate'));
  window.document.querySelector('[data-struct-view-agent]').click();
  await check(window, 'agents');
  assert.equal(window.document.querySelector('#header button'), null);
  await window.happyDOM.close();
});

test('the prompt expands and copies its complete text while collapsed', async () => {
  const window = page();
  let copied;
  window.navigator.clipboard.writeText = async (text) => {
    copied = text;
  };
  const card = window.document.querySelector('.struct-setup-prompt');
  const expand = card.querySelector('.struct-prompt-expand');
  assert.equal(expand.getAttribute('aria-controls'), card.querySelector('pre').id);
  expand.click();
  assert.equal(expand.getAttribute('aria-expanded'), 'true');
  assert.equal(expand.textContent, 'Show less');
  assert.ok(expand.querySelector('.struct-prompt-chevron'));
  expand.click();
  assert.equal(expand.getAttribute('aria-expanded'), 'false');
  const copy = card.querySelector('[data-struct-copy-prompt]');
  copy.click();
  await new Promise(setImmediate);
  assert.equal(copied, card.querySelector('code').textContent);
  assert.equal(copy.textContent, 'Copied');
  assert.equal(copy.disabled, false);
  assert.equal(card.dataset.expanded, 'false');
  await window.happyDOM.close();
});

test('clipboard denial expands and selects the prompt for manual copying', async () => {
  const window = page();
  window.navigator.clipboard.writeText = async () => {
    throw new Error('Denied');
  };
  const card = window.document.querySelector('.struct-setup-prompt');
  card.querySelector('[data-struct-copy-prompt]').click();
  await new Promise(setImmediate);
  assert.equal(card.dataset.expanded, 'true');
  assert.equal(window.getSelection().toString(), card.querySelector('code').textContent);
  assert.match(card.querySelector('[role="status"]').textContent, /Copy unavailable/);
  assert.equal(card.querySelector('[data-struct-copy-prompt]').textContent, 'Copy prompt');
  await window.happyDOM.close();
});
