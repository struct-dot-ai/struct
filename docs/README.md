# Struct docs

Customer-facing documentation for Struct, published with Mintlify at docs.struct.ai.

- `docs.json` holds the navigation, theme, and redirects from old page paths.
- Documentation is organized into Get started, Observability, Agent, Integrations,
  Account, Self-hosting, CLI, MCP, API, Changelog and Help. Integrations has expandable Code,
  Collaboration, Observability, Databases and Your own tools categories.
- `agent/` describes the optional Struct Agent. "For agents" is the documentation
  audience, which can use any compatible coding agent.

## Human and agent views

Each topic has one URL. `audience.js` mounts a fixed bottom-center text-only HUMAN / AGENT switch outside the
Mintlify navbar; `audience.css` styles the selected view. Native buttons preserve
keyboard activation, and bottom spacing includes the mobile safe area. It uses
Mintlify's `mintlify:navigate` event to reapply the view and filter the contents
links after navigation. `?audience=agents` opens a guide directly in the agent view.
Preference storage is optional. Agent instructions stay static and export without
JavaScript; the shared prompt card hydrates in the human browser view.

Mintlify's heading/body `fonts` settings load Geist Mono and Geist respectively.
`audience.css` declares the variable JetBrains Mono font faces for agent reading.
Human reading uses Geist Sans at 16px. Agent guides use 15px text with 2.0 line
height, smaller headings/navigation/code, and extra heading/paragraph/list spacing.
Code, keyboard shortcuts,
prompt previews and the HUMAN / AGENT switch stay monospaced in either view.
System sans-serif and monospace fallbacks remain.
Buttons, containers and inputs share a 4px corner radius;
nested audience segments use 2px. Radius tokens also cover Mintlify's rounded
surfaces without changing circular avatars, radio controls or switch tracks.
Content headings, page labels and buttons keep their source casing with normal
letter spacing in both views. Only top-level left navigation section headings
and the HUMAN / AGENT toggle use uppercase. Expandable subsections keep their
source casing in both closed and open states, as does the right "On this page"
sidebar. Command names, page titles and body text also keep their casing.
Expandable subsection labels use regular weight in both states. Reading text is
charcoal in light mode, with stronger secondary text and bright neutral text in
dark mode. Keep brand links, active navigation, code syntax and CTA contrast intact.

The text-only HUMAN / AGENT switch and navbar share the same fill, border and 8px
backdrop blur. Light mode uses 60% opacity at the top and 75% after scrolling; dark
mode uses a transparent top and 75% after scrolling. The dock follows Mintlify's
`data-is-opaque` state via CSS, including during theme changes. Keep an opaque
fallback for browsers without backdrop-filter support. Agent accents are neutral.

Use this content contract (see `quickstart.mdx`). Import `SetupPrompt` from
`/snippets/setup-prompt.mdx`; its single `prompt` string is both the expandable
code preview and the copied text. Each card places a link-style View as agent
action beside Copy prompt. It selects the agent view and updates the floating switch and
URL; the floating switch returns to the human view. Page headers have no audience
control:

- Put the human explanation and task-specific `SetupPrompt` in a
  `Visibility for="humans"` block containing `.struct-human-content`.
- Put executable instructions in a static `.struct-agent-content` block. Audience
  controls identify the view; do not add a second badge above the instructions.
- Keep factual concept, security and changelog content shared when a separate
  setup workflow adds nothing. Account retains human billing and ownership actions.
- Address the agent reader directly: "you" runs commands, inspects evidence and
  asks the person for missing access. "Struct Agent" names the optional teammate
  being configured, not the reader. Keep human-oriented introductions in the human
  block and put agent introductions in static agent content. Shared frontmatter
  descriptions should describe the task without saying "give your agent" or
  assuming the reader can personally approve an OAuth grant or claim a workspace.

Markdown exports omit the human block and keep the full agent procedure without
JavaScript or a stored audience preference. Prompts link to the canonical `.md`
page. Never use client state to generate instructions that agents need to fetch.
Every setup guide must inspect existing state, use supported CLI operations,
identify any human consent or missing CLI control, and verify the actual result.

Keep removed routes in `docs.json` as direct redirects to current pages. Preserve
generated permission imports and stable catalog URLs, which may use those redirects.
CLI publication is separate from server deployment: label unreleased commands.

## Formatted guides and machine-readable exports

Both audiences use normal rendered documentation with distinct reading fonts.
The raw Quickstart Markdown presentation experiment was retired at
the user's request. Do not recreate its client-side serializer, heading-anchor
replacement or extra Copy Markdown toolbar. Keep agent instructions static and
Mintlify's canonical `.md` exports available from the same source.

## Generated permission snippets

The files under `snippets/permissions/` come from the Cloud connection permission catalog. The integration pages import these files directly. To change permissions, update the catalog first and include the generated snippets in a docs pull request. You can preview the complete site using the checked-in files.

## Observability skill download

Keep the standalone [MIT license](downloads/struct-observability-LICENSE.txt) available for versions 0.3.0 through 0.3.2. Preserve the published ZIPs unchanged. Include the license in any new ZIP.

The [Struct plugin repository](https://github.com/struct-dot-ai/agent-skills) maintains newer releases. Verify the published archive and its checksum before updating installation links.

## Preview locally

```bash
npm i -g mint
mint dev
```

Then open http://localhost:3000.

After changing `audience.js`, hard-refresh the preview: Mintlify runs custom
scripts once per page load, so an existing tab can retain the previous handler.

## Checks

```bash
mint validate --telemetry=false --format json
mint broken-links
```

Run the audience switch and clipboard tests from this directory with Node.js 22 or later.

```sh
npm ci --prefix ../docs-tests --ignore-scripts
npm test --prefix ../docs-tests
python3 ../docs-tests/check_download.py
python3 ../docs-tests/check_guides.py
```

Check that the exported Markdown includes the agent steps. In the preview, verify keyboard navigation, switching audiences on a mobile screen and copying a prompt. Publishing is managed separately from local previews.
