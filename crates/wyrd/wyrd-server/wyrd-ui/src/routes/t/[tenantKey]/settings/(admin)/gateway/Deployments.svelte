<!--
  Gateway → Deployments: each configured route with its adapter, model allowlist, access and the named
  credential it uses. Open admits anyone holding a covering gateway invoke grant; Granted admits only grants
  scoped to the deployment or its models, which Roles manages. The credential links to Secrets, which owns it.
-->
<script lang="ts">
  import { page } from '$app/state';
  import { adapterLabel, credentialOf, modelPath } from '$lib/gateway';
  import Refusal from '../Refusal.svelte';
  import type { PageData } from './$types';

  interface Props {
    data: Extract<PageData, { tab: 'deployments' }>;
    here: (change: Record<string, string | null>) => string;
    to: (path: string, params?: Record<string, string>) => string;
  }
  let { data, here, to }: Props = $props();
  const deployments = $derived(data.deployments.value ?? []);
  const open = $derived(deployments.find((d) => d.name === page.url.searchParams.get('d')) ?? null);
  const ACCESS = { open: 'Open', granted: 'Granted only' } as const;
  const credentialState = (name: string | null) => (name ? data.credentials.value?.find((c) => c.name === name)?.state : undefined);
  const cooling = (name: string) => data.status.value?.deployments.some((d) => d.deployment === name && d.cooling_down) ?? false;
  /**
   * Whether new calls are refused, and why, from the credential's owner and this server's status; a missing or
   * revoked key refuses, and a failed read leaves the state unknown rather than healthy.
   */
  function state(d: (typeof deployments)[number]) {
    const credential = credentialOf(d);
    const known = credentialState(credential);
    if (credential && data.credentials.value && known !== 'active')
      return ['danger', '✕', 'Refusing calls', `${known === 'revoked' ? 'Its credential was revoked' : 'Its credential does not exist'}. New calls are refused until the deployment uses an active key.`] as const;
    if (cooling(d.name)) return ['warn', '!', 'Cooling down', 'Its provider failed recently. Until the cooldown ends this server tries its other candidates first and calls it only when none answers; other servers keep their own.'] as const;
    if ((credential && !data.credentials.value) || !data.status.value)
      return ['off', '?', 'Status unknown', `${credential && !data.credentials.value ? 'Its credential' : "This server's status"} could not be read, so whether new calls are admitted is unknown.`] as const;
    return ['ok', '✓', 'Admitting calls', null] as const;
  }
  const naming = (name: string) =>
    (data.fallback.value?.rules ?? []).filter(
      (rule) => (typeof rule.scope !== 'string' && 'model' in rule.scope && rule.scope.model.model.deployment === name) || rule.candidates.some((c) => c.deployment === name)
    );
  const scopeText = (scope: (NonNullable<typeof data.fallback.value>)['rules'][number]['scope']) =>
    scope === 'global' ? 'all calls' : 'operation' in scope ? scope.operation.operation : modelPath(scope.model.model);
</script>

{#if data.deployments.problem}
  <Refusal problem={data.deployments.problem} action="Manage the LLM Gateway" />
{:else}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
  <div class="tablewrap" role="region" aria-label="Deployments" tabindex="0">
    <table>
      <thead><tr><th>Deployment</th><th>Adapter</th><th>Allowed models</th><th>Access</th><th>Credential</th><th>Status</th></tr></thead>
      <tbody>
        {#each deployments as d (d.name)}
          {@const [tone, glyph, label] = state(d)}
          {@const credential = credentialOf(d)}
          <tr class:selected={open?.name === d.name}>
            <td class="nowrap"><a href={here({ d: open?.name === d.name ? null : d.name })} aria-expanded={open?.name === d.name}><b>{d.name}</b></a></td>
            <td class="nowrap">{adapterLabel(d.adapter)}</td>
            <td>{#each d.models ?? [] as m (m)}<span class="role mono">{m}</span>{:else}<span class="muted">Any model</span>{/each}</td>
            <td class="nowrap">{ACCESS[d.access ?? 'open']}</td>
            <td class="nowrap">{#if credential}<a class="mono" href={to('secrets', { key: credential })}>{credential}</a>{:else}<span class="muted">None</span>{/if}</td>
            <td><span class="pill {tone}"><span class="g" aria-hidden="true">{glyph}</span>{label}</span></td>
          </tr>
        {:else}
          <tr><td colspan="6" class="muted">No deployments. Callers have nowhere to send model calls.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>

  {#if open}
    {@const [tone, , label, reason] = state(open)}
    {@const credential = credentialOf(open)}
    <section class="card detail" aria-labelledby="dep-title" data-testid="deployment-detail">
      <header>
        <h2 id="dep-title">{open.name}</h2>
        <span class="right"><a class="app-control" href={here({ d: null })}>Close</a></span>
      </header>
      {#if reason}
        <div class="cardbody" data-testid="deployment-state">
          <div class="note warn"><span class="g" aria-hidden="true">!</span><div class="grow"><b>{label}.</b> {reason}{#if tone === 'danger' && credential} <a href={to('secrets', { key: credential })}>Open {credential} in Secrets</a>{/if}</div></div>
        </div>
      {/if}
      <div class="cardbody">
        <dl class="dl">
          <dt>Adapter</dt><dd>{adapterLabel(open.adapter)}</dd>
          <dt>Callers address</dt><dd>{#each open.models ?? [] as m (m)}<span class="role mono">{open.name}/{m}</span>{:else}<span class="role mono">{open.name}/&lt;model&gt;</span>{/each}</dd>
          <dt>Access</dt>
          <dd>
            {(open.access ?? 'open') === 'open' ? 'Open: anyone with a gateway invoke grant that covers it.' : 'Granted only: grants scoped to this deployment or its models.'}
            <a href={to('roles')}>Grants are in Roles</a>
          </dd>
          <dt>Credential</dt>
          <dd>{#if credential}<a class="mono" href={to('secrets', { key: credential })}>{credential}</a> <span class="muted small">Replace, revoke or renew it in Secrets.</span>{:else}<span class="muted">None: the provider needs no key.</span>{/if}</dd>
          <dt>Fallback rules</dt>
          <dd>
            {#each naming(open.name) as rule, i (i)}<span class="role mono">{scopeText(rule.scope)} → {rule.candidates.map(modelPath).join(', ')}</span>{:else}<span class="muted">None name this deployment.</span>{/each}
            <a href={to('gateway', { tab: 'controls' })}>Controls</a>
          </dd>
        </dl>
      </div>
      <div class="cardfoot"><span>Calls through this deployment</span><a href={to('/observe', { signal: 'traces', where: JSON.stringify([{ column: 'service_name', value: 'wyrd.gateway' }]) })}>Open calls in Observe</a></div>
    </section>
  {/if}
{/if}

<style>
  /* As the mock: a credential is a link to Secrets, in the link colour. */
  a.mono {
    color: var(--declare);
    text-decoration: none;
  }
  .detail {
    margin-top: 16px;
  }
  .detail .note {
    margin-bottom: 0;
  }
</style>
