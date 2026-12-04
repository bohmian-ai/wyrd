<script lang="ts">
  import Pill from '$lib/Pill.svelte';
  import type { PageProps } from './$types';
  let { data, form }: PageProps = $props();
  type Admin = (typeof data.admins)[number];
  /** How this principal proves itself: the root key, the platform identity provider, or a platform password. */
  const method = (admin: Admin) =>
    admin.principal_kind === 'global_admin' ? 'Root key' : admin.match_claim ? (admin.subject ? 'Platform SSO' : 'Platform SSO · not signed in yet') : 'Password';
  let adding = $state(false);
  let resetting = $state<string | null>(null);
</script>

<header class="pagehead">
  <div><h1>Admins</h1><p>People who can administer this Wyrd deployment.</p></div>
  <div class="actions"><button class="app-control primary" type="button" onclick={() => (adding = !adding)}>{adding ? 'Cancel' : 'Add admin'}</button></div>
</header>

{#if form?.notice}<p class="note" role="status" style="margin-bottom:14px">{form.notice}</p>{/if}
{#if form?.problem}<p class="app-problem" role="alert" style="margin-bottom:14px">{form.problem.title} <code>{form.problem.code}</code></p>{/if}

{#if adding}
  <section class="card" aria-label="Add platform admin">
    <header><h2>Add platform admin</h2></header>
    <form class="form" method="POST" action="?/register" style="padding:16px 20px;display:grid;gap:12px;max-width:440px">
      <label class="field"><span>Username</span><input class="app-input" name="name" required autocomplete="off" placeholder="alice" /></label>
      <label class="field"><span>Initial password (15+ characters)</span><input class="app-input" type="password" name="password" required minlength="15" autocomplete="new-password" /></label>
      <div style="display:flex;gap:8px"><button class="app-control primary" type="submit">Create admin</button><button class="app-control" type="button" onclick={() => (adding = false)}>Cancel</button></div>
    </form>
  </section>
{/if}

<!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
<div class="tablewrap" role="region" aria-label="Admins" tabindex="0">
  <table>
    <thead><tr><th>Name</th><th>Signs in with</th><th>Status</th><th><span class="sr-only">Actions</span></th></tr></thead>
    <tbody>
      {#each data.admins as admin (admin.principal_id)}
        {@const you = admin.principal_id === data.session.principal_id}
        <tr>
          <td><b data-testid={you ? 'operator' : undefined}>{admin.name}</b>{#if you}{' '}<span class="muted">(you)</span>{/if}</td>
          <td>{method(admin)}</td>
          <td><Pill tone={admin.status === 'active' ? 'ok' : 'off'} label={admin.status === 'active' ? 'Active' : 'Suspended'} /></td>
          <td class="right">
            <div style="display:inline-flex;gap:6px;align-items:center;justify-content:flex-end">
              {#if admin.principal_kind === 'user'}
                <button class="app-control" type="button" onclick={() => (resetting = resetting === admin.principal_id ? null : admin.principal_id)}>Set password</button>
              {/if}
              {#if you}
                <form method="POST" action="/platform/ui/logout"><button class="app-control" type="submit">Sign out</button></form>
              {:else}
                <form method="POST" action="?/status">
                  <input type="hidden" name="id" value={admin.principal_id} />
                  <input type="hidden" name="name" value={admin.name} />
                  <input type="hidden" name="status" value={admin.status === 'active' ? 'suspended' : 'active'} />
                  <button class="app-control" type="submit">{admin.status === 'active' ? 'Suspend' : 'Restore'}</button>
                </form>
              {/if}
            </div>
          </td>
        </tr>
        {#if resetting === admin.principal_id}
          <tr>
            <td colspan="4">
              <form method="POST" action="?/password" style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
                <input type="hidden" name="id" value={admin.principal_id} />
                <input type="hidden" name="name" value={admin.name} />
                <input class="app-input" type="password" name="password" required minlength="15" autocomplete="new-password" placeholder="New password (15+ characters)" style="max-width:300px" />
                <button class="app-control primary" type="submit">Save password</button>
                <button class="app-control" type="button" onclick={() => (resetting = null)}>Cancel</button>
              </form>
            </td>
          </tr>
        {/if}
      {/each}
    </tbody>
  </table>
</div>
{#if data.next}<p style="margin-top:12px"><a href="?after={encodeURIComponent(data.next)}">More admins</a></p>{/if}
