<!--
  Settings → Billing, SaaS only: the current period's estimate, issued invoices and the payment method. Billing
  is its own permission, apart from workspace administration: a workspace admin without it sees Usage but none
  of this. Invoice files and payment changes belong to the billing provider; the preview contacts nothing.
-->
<script>
  import { env, loc, here, href } from './state.svelte.js';
  import { fmtGB, fmtMoney, fmtDay, fmtInstant } from './format.js';
  import { COUNTED_THROUGH, PAYMENT, PLAN, estimate, invoices, periodsFor } from './usage-data.js';

  const current = $derived(periodsFor(env.plan)[0]);
  const est = $derived(estimate(current, env.plan));
  const list = $derived(invoices(env.plan));
  const open = $derived(list.find((i) => i.id === loc.params.invoice) ?? null);
  let notice = $state('');
  const usd = (n) => fmtMoney(n, PLAN.currency);
  const monthName = (ms) => new Date(ms).toLocaleString('en-US', { month: 'long', year: 'numeric', timeZone: 'UTC' });
</script>

<header class="pagehead">
  <div><h1>Billing</h1><p>{env.deploy === 'saas' ? "Charges for ui-live's Wyrd plan." : 'ui-live runs on self-hosted Wyrd.'}</p></div>
</header>

{#if env.deploy !== 'saas'}
  <div class="empty card" data-testid="billing-self-hosted">
    <b>Self-hosted workspaces have no billing</b>
    <p>Usage shows what this workspace stores.</p>
    <a class="app-control" href={href('settings/usage')}>Open Usage</a>
  </div>
{:else if env.billing !== 'authorized'}
  <div class="app-problem" data-state="unauthorized" data-testid="billing-denied">
    <strong>⊘ You can't view billing for this workspace</strong>
    <p>Billing is a separate permission from workspace administration. Ask a billing owner to grant it. Usage is still available to you.</p>
    <code>WYRD_PERMISSION_403_DENIED_RBAC</code>
  </div>
  <a class="app-control" href={href('settings/usage')}>Open Usage</a>
{:else}
  <div role="status" aria-live="polite">
    {#if notice}<div class="note" data-testid="billing-notice"><span class="g" aria-hidden="true">●</span><div class="grow">{notice}</div><button class="app-control" type="button" onclick={() => (notice = '')}>Dismiss</button></div>{/if}
  </div>

  <section class="card" aria-labelledby="estimate-title" data-testid="estimate">
    <header>
      <h2 id="estimate-title">{monthName(current.start)}</h2>
      <span class="pill info"><span class="g" aria-hidden="true">●</span>Estimate, not an invoice</span>
      <span class="sample">Sample prices</span>
    </header>
    <div class="cardbody">
      <dl class="dl">
        <dt>Plan</dt><dd>{PLAN.name}, version {PLAN.version}</dd>
        <dt>Billing period</dt><dd>{fmtDay(current.start)} – {fmtDay(current.end - 1)} 2026, UTC</dd>
        <dt>Usage counted through</dt><dd>{fmtInstant(COUNTED_THROUGH)}</dd>
        <dt>Included ingress</dt><dd>{fmtGB(PLAN.allowance)} · {fmtGB(current.total)} used so far</dd>
        <dt>Beyond the allowance</dt><dd>{env.plan === 'overage' ? `Overage at ${usd(PLAN.overagePerGB)} per GB` : 'Hard cap: new ingress is refused until the next period'}</dd>
        <dt>Plan charge</dt><dd class="num left">{usd(PLAN.base)}</dd>
        {#if env.plan === 'overage'}<dt>Overage so far</dt><dd class="num left">{usd(est.overage)}{est.over === 0 ? ' · within the allowance' : ''}</dd>{/if}
        <dt>Estimated total</dt><dd><b>{usd(est.total)}</b> <span class="muted small">changes until the period closes; the invoice is final</span></dd>
      </dl>
    </div>
  </section>

  <section class="card" aria-labelledby="invoices-title">
    <header><h2 id="invoices-title">Invoices</h2></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="tablewrap flat" role="region" aria-label="Invoices" tabindex="0">
      <table>
        <thead><tr><th>Invoice</th><th>Period</th><th>Issued</th><th class="right">Ingress</th><th class="right">Amount</th><th>Status</th><th class="right"><span class="sr-only">Actions</span></th></tr></thead>
        <tbody>
          {#each list as inv (inv.id)}
            <tr class:selected={open?.id === inv.id}>
              <td class="mono nowrap">{inv.id}</td>
              <td class="nowrap">{monthName(inv.period.start)}</td>
              <td class="nowrap">{fmtDay(inv.issued)}</td>
              <td class="num">{fmtGB(inv.period.total)}</td>
              <td class="num">{usd(inv.total)}</td>
              <td><span class="pill ok"><span class="g" aria-hidden="true">✓</span>Paid</span></td>
              <td class="right"><a class="app-control" href={here({ invoice: open?.id === inv.id ? null : inv.id })} aria-expanded={open?.id === inv.id}>{open?.id === inv.id ? 'Close' : 'View'}</a></td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if open}
      <div class="cardbody detail" data-testid="invoice-detail">
        <h3>{open.id} · {monthName(open.period.start)}</h3>
        <table class="lines">
          <tbody>
            {#each open.lines as line (line.label)}<tr><td>{line.label}</td><td class="num">{usd(line.amount)}</td></tr>{/each}
            <tr><td><b>Total</b></td><td class="num"><b>{usd(open.total)}</b></td></tr>
          </tbody>
        </table>
        <p class="muted small">Issued {fmtDay(open.issued)}, due {fmtDay(open.due)}.</p>
        <div class="buttons"><button class="app-control" type="button" onclick={() => (notice = `Preview: ${open.id} would download from the billing provider. Nothing was requested.`)}>Download PDF</button></div>
      </div>
    {/if}
  </section>

  <section class="card" aria-labelledby="payment-title" data-testid="payment">
    <header><h2 id="payment-title">Payment method</h2><span class="sample">Sample</span></header>
    <div class="row">
      <div class="label"><b>{PAYMENT.brand} ending {PAYMENT.last4}</b><span>Expires {PAYMENT.expires} · invoices sent to {PAYMENT.contact}</span></div>
      <div class="ctl"><button class="app-control" type="button" onclick={() => (notice = 'Preview: changing the payment method opens the billing provider. Nothing was sent.')}>Change</button></div>
    </div>
  </section>
{/if}

<style>
  .flat { border: 0; border-radius: 0; }
  .detail { border-top: 1px solid var(--border-soft); display: grid; gap: 10px; }
  .detail h3 { font-size: 14px; font-weight: var(--weight-strong); }
  .lines { max-width: 560px; }
  .lines td { padding: 6px 0; }
  .left { text-align: left; }
</style>
