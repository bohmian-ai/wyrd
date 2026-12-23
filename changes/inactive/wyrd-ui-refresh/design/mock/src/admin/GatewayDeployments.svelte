<!--
  Gateway → Deployments: each configured route with its adapter, model allowlist, access and the named
  credential it uses. Open admits anyone holding a covering gateway invoke grant; Granted admits only grants
  scoped to the deployment or its models, which Roles manages. The credential links to Secrets, which owns it.
-->
<script>
  import { loc, here, href } from './state.svelte.js';
  import { DEPLOYMENTS } from './gateway-data.js';
  import { policy } from './gateway-store.svelte.js';

  const open = $derived(DEPLOYMENTS.find((d) => d.key === loc.params.d) ?? null);
  const STATE = { active: ['ok', '✓', 'Admitting calls'], refusing: ['danger', '✕', 'Refusing calls'] };
  const ACCESS = { open: 'Open', granted: 'Granted only' };
  const fallbacksNaming = (d) => policy.fallback.filter((r) => r.scope.includes(`${d.key}/`) || r.candidates.some((c) => c.startsWith(`${d.key}/`)));
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div class="tablewrap" role="region" aria-label="Deployments" tabindex="0">
  <table>
    <thead><tr><th>Deployment</th><th>Adapter</th><th>Allowed models</th><th>Access</th><th>Credential</th><th>Status</th></tr></thead>
    <tbody>
      {#each DEPLOYMENTS as d (d.key)}
        {@const [tone, glyph, label] = STATE[d.state]}
        <tr class:selected={open?.key === d.key}>
          <td class="nowrap"><a href={here({ d: open?.key === d.key ? null : d.key })} aria-expanded={open?.key === d.key}><b>{d.name}</b></a><br /><span class="mono muted">{d.key}</span></td>
          <td class="nowrap">{d.adapter}</td>
          <td>{#each d.models as m (m)}<span class="role mono">{m}</span>{/each}</td>
          <td class="nowrap">{ACCESS[d.access]}{#if d.grants.length}<br /><span class="muted small">{d.grants.join(', ')}</span>{/if}</td>
          <td class="nowrap"><a class="mono" href={href('settings/secrets', { key: d.credential })}>{d.credential}</a></td>
          <td><span class="pill {tone}"><span class="g" aria-hidden="true">{glyph}</span>{label}</span></td>
        </tr>
      {/each}
    </tbody>
  </table>
</div>

{#if open}
  <section class="card detail" aria-labelledby="dep-title" data-testid="deployment-detail">
    <header>
      <h2 id="dep-title">{open.name}</h2><span class="mono muted">{open.key}</span>
      <span class="right"><a class="app-control" href={here({ d: null })}>Close</a></span>
    </header>
    {#if open.state === 'refusing'}
      <div class="cardbody"><div class="note warn"><span class="g" aria-hidden="true">!</span><div class="grow">{open.reason}. New calls are refused until the deployment uses an active key. <a href={href('settings/secrets', { key: open.credential })}>Open {open.credential} in Secrets</a></div></div></div>
    {/if}
    <div class="cardbody">
      <dl class="dl">
        <dt>Adapter</dt><dd>{open.adapter}</dd>
        <dt>Callers address</dt><dd>{#each open.models as m (m)}<span class="role mono">{open.key}/{m}</span>{/each}</dd>
        <dt>Access</dt>
        <dd>
          {open.access === 'open' ? 'Open: anyone with a gateway invoke grant that covers it.' : 'Granted only: grants scoped to this deployment or its models.'}
          {#if open.grants.length}<br /><span class="muted">Granted to {open.grants.join(', ')}.</span>{/if}
          <a href={href('settings/roles')}>Grants are in Roles</a>
        </dd>
        <dt>Credential</dt><dd><a class="mono" href={href('settings/secrets', { key: open.credential })}>{open.credential}</a> <span class="muted small">Replace, revoke or renew it in Secrets.</span></dd>
        <dt>Fallback rules</dt>
        <dd>
          {#each fallbacksNaming(open) as r (r.id)}<span class="role mono">{r.scope.replace(/^\w+:/, '')} → {r.candidates.join(', ')}</span>{:else}<span class="muted">None name this deployment.</span>{/each}
          <a href={href('settings/gateway', { tab: 'controls' })}>Controls</a>
        </dd>
      </dl>
    </div>
    <div class="cardfoot"><span>Calls through this deployment</span><a href={href('elsewhere/Observe', { deployment: open.key })}>Open calls in Observe</a></div>
  </section>
{/if}

<style>
  .detail { margin-top: 16px; }
  .detail .note { margin-bottom: 0; }
</style>
