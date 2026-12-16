(() => {
  const key = 'struct-docs-audience';
  const selector = '[data-struct-audience-option]';
  const cardControlSelector = 'button[data-struct-view-agent]';
  let audience = 'humans';

  function readPreference() {
    const requested = new URL(location.href).searchParams.get('audience');
    if (requested === 'humans' || requested === 'agents') return requested;
    try {
      return localStorage.getItem(key) === 'agents' ? 'agents' : 'humans';
    } catch {
      return audience;
    }
  }

  function render() {
    const url = new URL(location.href);
    url.searchParams.set('audience', audience);
    if (url.hash === '#struct-docs-audience') url.hash = '';
    if (url.href !== location.href) {
      // Use the public history API so Next updates its canonical URL too.
      // Reusing its internal history state skips that synchronization.
      history.replaceState(null, '', url);
    }
    try {
      localStorage.setItem(key, audience);
    } catch {
      /* Optional preference storage. The URL still identifies the view. */
    }
    if (document.documentElement.dataset.structAudience !== audience) {
      document.documentElement.dataset.structAudience = audience;
    }
    let dock = document.getElementById('struct-audience-dock');
    if (!dock) {
      dock = document.createElement('div');
      dock.id = 'struct-audience-dock';
      dock.className = 'struct-audience-switch';
      dock.setAttribute('role', 'group');
      dock.setAttribute('aria-label', 'Reading audience');
      for (const value of ['humans', 'agents']) {
        if (value === 'agents') {
          const divider = document.createElement('span');
          divider.className = 'struct-audience-divider';
          divider.setAttribute('aria-hidden', 'true');
          divider.textContent = '/';
          dock.append(divider);
        }
        const button = document.createElement('button');
        button.type = 'button';
        button.dataset.structAudienceOption = value;
        button.textContent = value === 'humans' ? 'HUMAN' : 'AGENT';
        dock.append(button);
      }
      // Outside Mintlify's header: backdrop filters can contain fixed descendants.
      document.body.append(dock);
    }
    dock.querySelectorAll(selector).forEach((button) => {
      button.setAttribute('aria-pressed', String(button.dataset.structAudienceOption === audience));
    });
    document.querySelectorAll('.struct-setup-prompt').forEach((card, index) => {
      const preview = card.querySelector('.struct-prompt-text');
      if (!preview.id) preview.id = `struct-prompt-preview-${index}`;
      card.querySelector('.struct-prompt-expand').setAttribute('aria-controls', preview.id);
    });
    // Keep Mintlify's desktop and mobile contents lists aligned with the visible guide.
    document.querySelectorAll('a[href^="#"]:not(.struct-audience-switch)').forEach((link) => {
      let id;
      try {
        id = decodeURIComponent(link.hash.slice(1));
      } catch {
        return;
      }
      const target = document.getElementById(id);
      const section = target?.closest('.struct-human-content, .struct-agent-content');
      const hidden =
        section &&
        section.classList.contains(
          audience === 'agents' ? 'struct-human-content' : 'struct-agent-content'
        );
      if (hidden) link.setAttribute('data-struct-hidden-toc', 'true');
      else link.removeAttribute('data-struct-hidden-toc');
    });
  }

  function toggle(event) {
    const control = event.target.closest?.(`${selector}, ${cardControlSelector}`);
    if (!control) return;
    event.preventDefault();
    audience = control.matches(cardControlSelector)
      ? 'agents'
      : control.dataset.structAudienceOption;
    render();
    // The card hides with the human view; keep keyboard focus on a visible control.
    if (control.matches(cardControlSelector)) {
      document.querySelector('[data-struct-audience-option="agents"]')?.focus();
    }
  }

  function expandPrompt(card, expanded) {
    card.dataset.expanded = String(expanded);
    const control = card.querySelector('.struct-prompt-expand');
    control.setAttribute('aria-expanded', String(expanded));
    control.querySelector('.struct-prompt-expand-label').textContent = expanded
      ? 'Show less'
      : 'Show full prompt';
  }

  async function promptAction(event) {
    const button = event.target.closest?.('[data-struct-copy-prompt], .struct-prompt-expand');
    const card = button?.closest('.struct-setup-prompt');
    if (!card) return;
    event.preventDefault();
    if (button.classList.contains('struct-prompt-expand')) {
      expandPrompt(card, button.getAttribute('aria-expanded') !== 'true');
      return;
    }
    const text = card.querySelector('.struct-prompt-text');
    const status = card.querySelector('.struct-prompt-status');
    button.disabled = true;
    try {
      await navigator.clipboard.writeText(text.textContent.trim());
      button.textContent = 'Copied';
      status.textContent = 'Prompt copied.';
      setTimeout(() => {
        button.textContent = 'Copy prompt';
      }, 2000);
    } catch {
      expandPrompt(card, true);
      const range = document.createRange();
      range.selectNodeContents(text);
      const selection = window.getSelection();
      selection?.removeAllRanges();
      selection?.addRange(range);
      status.textContent = 'Copy unavailable. The prompt is selected; press ⌘C or Ctrl+C.';
    } finally {
      button.disabled = false;
    }
  }

  audience = readPreference();
  document.documentElement.dataset.structAudience = audience;
  document.addEventListener('click', toggle, true);
  document.addEventListener('click', promptAction);
  window.addEventListener('popstate', () => {
    audience = readPreference();
    render();
  });
  window.addEventListener('storage', (event) => {
    if (event.key === key) {
      audience = event.newValue === 'agents' ? 'agents' : 'humans';
      render();
    }
  });
  window.addEventListener('mintlify:navigate', () => {
    const requested = new URL(location.href).searchParams.get('audience');
    if (requested === 'humans' || requested === 'agents') audience = requested;
    render();
  });
  render();
})();
