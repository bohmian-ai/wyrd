<!--
  Tenant Settings: PR 244's section list beside one work region (`settings/(admin)/+layout.svelte`), with LLM
  Gateway and Usage added to Workspace, and Billing there only for a SaaS workspace.
-->
<script>
  import Icon, { ICONS } from './Icon.svelte';
  import { env, href } from './state.svelte.js';
  let { current, children } = $props();
  const groups = $derived([
    ['Access', [['people', 'People', ICONS.people, 14], ['service-accounts', 'Service accounts', ICONS.service, 3], ['roles', 'Roles', ICONS.roles, 5]]],
    ['Security', [['sign-in', 'Sign-in', ICONS.signin, null], ['secrets', 'Secrets', ICONS.secrets, null]]],
    ['Workspace', [
      ['integrations', 'Integrations', ICONS.integrations, null],
      ['gateway', 'LLM Gateway', ICONS.gateway, null],
      ['usage', 'Usage', ICONS.usage, null],
      ...(env.deploy === 'saas' ? [['billing', 'Billing', ICONS.billing, null]] : []),
    ]],
  ]);
</script>

<div class="ui-admin" data-scope="tenant">
  <div class="admin">
    <nav class="sections" aria-label="Settings">
      {#each groups as [title, items] (title)}
        <div class="group">
          <h2>{title}</h2>
          {#each items as [key, label, icon, count] (key)}
            <a href={href(`settings/${key}`)} aria-current={current === key ? 'page' : undefined}>
              <Icon d={icon} />{label}
              {#if count !== null}<span class="count">{count}</span>{/if}
            </a>
          {/each}
        </div>
      {/each}
    </nav>
    <div class="work">{@render children()}</div>
  </div>
</div>
