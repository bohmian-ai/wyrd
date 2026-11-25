<!--
  What one exact Service version declares about where it runs, and how its
  records come to carry this version's UID. Both are the declaration only;
  what was observed is the main column's.
-->
<script lang="ts">
  import { Panel, StatusPill, fmtYaml } from 'wyrd-ai-ui';
  import type { CardTypes } from 'wyrd-ai';
  import type { Loaded } from 'wyrd-ai-ui/loaders';
  import type { ServiceTelemetry } from '$lib/overview';
  import { SERVICE_WINDOW, type ServiceSelection } from '$lib/service-host';

  interface Props {
    spec: CardTypes.ServiceSpec;
    selection: ServiceSelection;
    /** The Service's telemetry read: whether any span names it is what the pill says. */
    telemetry: Loaded<ServiceTelemetry>;
  }

  let { spec, selection, telemetry }: Props = $props();

  /** Whether spans recorded this Service in the window: what was observed, never inferred from the declaration. */
  const receiving = $derived(telemetry.state === 'populated' ? (telemetry.data.service.spans ?? 0) > 0 : undefined);

  /** The declared deployment facts, in the mock's order; an undeclared one is absent. */
  const facts = $derived(
    [
      ['service_type', spec.service_type],
      ['entry_point', spec.entry_point],
      ['runtime', spec.runtime ? [spec.runtime.kind, spec.runtime.framework, spec.runtime.mode].filter(Boolean).join(' · ') : undefined],
      ['deployment', spec.deployment && Object.keys(spec.deployment).length ? fmtYaml(spec.deployment).trim() : undefined],
      ['tables', spec.tables?.length ? spec.tables.map((table) => JSON.stringify(table)).join(', ') : undefined],
      ['credentials', spec.credential_refs?.length ? `${spec.credential_refs.length} refs` : undefined]
    ].filter((fact): fact is [string, string] => typeof fact[1] === 'string' && fact[1] !== '')
  );
</script>

<Panel title="Deployment" note="declared">
  {#if facts.length}
    <dl class="kv" aria-label="Deployment">
      {#each facts as [key, value] (key)}<dt>{key}</dt><dd>{value}</dd>{/each}
    </dl>
  {:else}
    <p class="sub">This version declares no deployment facts.</p>
  {/if}
</Panel>

<Panel title="Telemetry correlation" note="how records name this exact version">
  {#snippet tools()}
    {#if receiving !== undefined}<StatusPill tone={receiving ? 'ok' : 'neutral'} label={receiving ? 'receiving' : `nothing in ${SERVICE_WINDOW}`} />{/if}
  {/snippet}
  <div class="how">
    <span class="sub">Authenticate the running Service with a credential bound to this Service version; its spans, logs and Gateway calls then record workload_card_uid.</span>
    <span class="sub">Set the record attribute wyrd.card_uid to the exact Card a span or log is about; it records subject_card_uid.</span>
    <pre aria-label="Subject attribute">{[
        `# ${selection.service.ref.name}@${selection.service.ref.version}\nwyrd.card_uid=${selection.service.uid}`,
        ...selection.components.flatMap((component) => (component.uid ? [`# ${component.alias} · ${component.ref.name}@${component.ref.version}\nwyrd.card_uid=${component.uid}`] : []))
      ].join('\n')}</pre>
  </div>
</Panel>

<style>
  .kv {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 6px 12px;
    margin: 0;
    font: 12px var(--font-mono);
  }
  dt {
    color: var(--muted);
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }
  .how {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .sub {
    margin: 0;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }
  pre {
    margin: 0;
    overflow-x: auto;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 8px 10px;
    background: var(--surface);
    font: 11px var(--font-mono);
  }
</style>
