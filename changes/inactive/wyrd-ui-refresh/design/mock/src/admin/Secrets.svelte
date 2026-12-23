<!--
  Settings → Secrets, reproduced from PR 244 (`settings/(admin)/secrets/+page.svelte`) so the Gateway's
  credential links land somewhere reviewable. Values are write-only. In the preview, Add, Replace, Renew and
  Revoke change only this tab's list and say that nothing was stored.
-->
<script>
  import Overlay from './Overlay.svelte';
  import { loc, href } from './state.svelte.js';
  import { fmtInstant } from './format.js';

  const gw = (d, name) => [`Gateway: ${name}`, href('settings/gateway', { tab: 'deployments', d })];
  let secrets = $state([
    { id: 'gateway:openai-prod', name: 'openai-prod', kind: 'OpenAI API key', usedBy: [gw('support-chat', 'Support chat'), gw('eval-judge', 'Eval judge')], rotated: Date.UTC(2026, 9, 2, 9, 12), state: 'active', replace: true, renew: true, revoke: true },
    { id: 'gateway:anthropic-main', name: 'anthropic-main', kind: 'Anthropic API key', usedBy: [gw('summaries', 'Summaries')], rotated: Date.UTC(2026, 8, 14, 16, 40), state: 'active', replace: true, renew: true, revoke: true },
    { id: 'gateway:gemini-team', name: 'gemini-team', kind: 'Google Gemini API key', usedBy: [gw('embeddings', 'Embeddings')], rotated: Date.UTC(2026, 10, 3, 11, 5), state: 'active', replace: true, renew: true, revoke: true },
    { id: 'gateway:vertex-sa', name: 'vertex-sa', kind: 'Google Vertex service account', usedBy: [gw('vertex-batch', 'Vertex batch')], rotated: Date.UTC(2026, 6, 21, 8, 0), state: 'revoked', replace: false, renew: false, revoke: false },
    { id: 'operator:build-runner', name: 'build-runner', kind: 'Operator token', usedBy: [['Operator build-runner', null]], rotated: Date.UTC(2026, 10, 18, 7, 30), state: 'active', replace: true, renew: true, revoke: false },
    { id: 'oidc:okta', name: 'Okta client secret', kind: 'Sign-in (OIDC)', usedBy: [['Sign-in with Okta', href('settings/sign-in')]], rotated: null, state: 'active', replace: 'stage', renew: false, revoke: false },
  ]);
  const base = href('settings/secrets');
  const find = (param) => secrets.find((s) => s.id === loc.params[param]) ?? null;
  const replacing = $derived(find('replace'));
  const revoking = $derived(find('confirm'));
  const adding = $derived(loc.params.drawer === 'add');
  const highlight = $derived(loc.params.key);
  const STATE = { active: ['ok', '✓', 'Active'], revoked: ['off', '–', 'Revoked'] };
  const PROVIDERS = [['openai', 'OpenAI'], ['anthropic', 'Anthropic'], ['gemini', 'Google Gemini'], ['vertex', 'Google Vertex']];
  let done = $state('');

  function finish(message) {
    done = `${message} Preview only: no value was sent or stored.`;
    location.hash = base;
  }
  function add(event) {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    const name = String(data.get('name')).trim();
    const provider = PROVIDERS.find(([v]) => v === data.get('provider'))[1];
    secrets.push({ id: `gateway:${name}`, name, kind: `${provider} API key`, usedBy: [['Not used yet', null]], rotated: Date.now(), state: 'active', replace: true, renew: true, revoke: true });
    finish(`Added ${name}.`);
  }
  function replace(event) {
    event.preventDefault();
    replacing.rotated = Date.now();
    finish(`Replaced ${replacing.name}.`);
  }
  function revoke() {
    revoking.state = 'revoked';
    revoking.replace = revoking.renew = revoking.revoke = false;
    finish(`Revoked ${revoking.name}.`);
  }
</script>

<header class="pagehead">
  <div><h1>Secrets</h1><p>Credentials ui-live stores for providers, Operators and sign-in. Values are write-only and never shown.</p></div>
  <div class="actions"><a class="app-control primary lg" href={href('settings/secrets', { drawer: 'add' })}>Add provider key</a></div>
</header>

{#if done}<div class="note ok" role="status" data-testid="secrets-done"><span class="g" aria-hidden="true">✓</span><div class="grow">{done}</div><button class="app-control" type="button" onclick={() => (done = '')}>Dismiss</button></div>{/if}

<div class="stats">
  <div class="stat"><span class="v">{secrets.filter((s) => s.state === 'active').length}</span><span class="k">Active</span></div>
  <div class="stat"><span class="v">{secrets.filter((s) => s.state === 'revoked').length}</span><span class="k">Revoked</span></div>
</div>

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div class="tablewrap" role="region" aria-label="Secrets" tabindex="0">
  <table>
    <thead><tr><th>Name</th><th>Used by</th><th>Last rotated</th><th>Status</th><th class="right"><span class="sr-only">Actions</span></th></tr></thead>
    <tbody>
      {#each secrets as s (s.id)}
        {@const [tone, glyph, label] = STATE[s.state]}
        <tr class:selected={highlight === s.name} data-secret={s.name}>
          <td class="nowrap"><b>{s.name}</b><br /><span class="muted small">{s.kind}</span></td>
          <td>{#each s.usedBy as [text, to], i (text)}{#if i}<br />{/if}{#if to}<a href={to}>{text}</a>{:else}{text}{/if}{/each}</td>
          <td><span class="muted">{s.rotated ? fmtInstant(s.rotated) : '—'}</span></td>
          <td><span class="pill {tone}"><span class="g" aria-hidden="true">{glyph}</span>{label}</span></td>
          <td class="right nowrap">
            {#if s.replace === 'stage'}
              <a class="app-control" href={href('settings/sign-in')}>Replace</a>
            {:else if s.replace}
              <a class="app-control" href={href('settings/secrets', { replace: s.id })}>Replace</a>
            {/if}
            {#if s.renew || s.revoke}
              <details class="menu">
                <summary class="app-control" aria-label="More actions for {s.name}">⋯</summary>
                <div class="menu-list">
                  {#if s.renew}<button type="button" onclick={(e) => { e.currentTarget.closest('details').open = false; done = `Renewed the encryption of ${s.name}. Preview only: nothing was stored.`; }}>Renew encryption<span>New data key; the value is unchanged</span></button>{/if}
                  {#if s.revoke}<a class="danger" href={href('settings/secrets', { confirm: s.id })}>Revoke…</a>{/if}
                </div>
              </details>
            {/if}
          </td>
        </tr>
      {/each}
    </tbody>
  </table>
</div>

{#if adding}
  <Overlay kind="drawer" title="Add provider key" close={base}>
    <form id="add" onsubmit={add}>
      <div class="field"><label for="add-name">Name</label><input id="add-name" class="app-input mono" name="name" required autocomplete="off" /><span class="hint">Gateway deployments refer to the key by this name.</span></div>
      <div class="field">
        <label for="add-provider">Provider</label>
        <select id="add-provider" class="app-input" name="provider">{#each PROVIDERS as [value, label] (value)}<option {value}>{label}</option>{/each}</select>
      </div>
      <div class="field"><label for="add-value">API key</label><input id="add-value" class="app-input mono" type="password" name="value" required autocomplete="off" /><span class="hint">Encrypted before it is stored. Wyrd never shows it again.</span></div>
    </form>
    {#snippet footer()}
      <a class="app-control" href={base}>Cancel</a>
      <button class="app-control primary" type="submit" form="add">Save key</button>
    {/snippet}
  </Overlay>
{/if}

{#if replacing}
  <Overlay kind="drawer" title="Replace {replacing.name}" close={base}>
    <form id="replace" onsubmit={replace}>
      <p class="muted">{replacing.kind} · {replacing.usedBy.map(([t]) => t).join(', ')}</p>
      <div class="field">
        <label for="replace-value">New value</label>
        <input id="replace-value" class="app-input mono" type="password" name="value" required autocomplete="off" />
        <span class="hint">Replaces the stored value at once. Encrypted before it is stored; Wyrd never shows it again.</span>
      </div>
    </form>
    {#snippet footer()}
      <a class="app-control" href={base}>Cancel</a>
      <button class="app-control primary" type="submit" form="replace">Replace</button>
    {/snippet}
  </Overlay>
{/if}

{#if revoking?.revoke}
  <Overlay kind="dialog" title="Revoke {revoking.name}?" close={base}>
    <p>Gateway deployments that use {revoking.name} stop admitting new calls. Revoking cannot be undone: a revoked key cannot be replaced or turned back on.</p>
    {#snippet footer()}
      <a class="app-control" href={base}>Cancel</a>
      <button class="app-control danger fill" type="button" onclick={revoke}>Revoke key</button>
    {/snippet}
  </Overlay>
{/if}

<style>
  :global(.ui-admin .drawer) form { display: grid; gap: 14px; }
</style>
