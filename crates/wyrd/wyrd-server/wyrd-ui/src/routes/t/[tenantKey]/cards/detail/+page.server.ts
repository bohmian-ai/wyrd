import {
  CardRefSchema,
  loadPanel,
  wyrdProblem,
  type ArtifactTableProps,
  type CardFactsProps,
  type CardHeaderProps,
  type ComponentName,
  type Problem,
  type PromptMessagesProps,
  type PromptVariablesProps,
  type RegisteredCard,
  type RelationshipListProps,
  type RunsOnProps,
  type UsedByProps,
  type VerifierDefinitionProps,
  type VersionDiffProps
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { CARD_TABS, PROMPT_TABS, SERVICE_TABS, SUBJECT_TABS, VERIFIER_TABS } from '$lib/cards-host';
import { loadServiceSections, serviceSelection, type ServiceSelection } from '$lib/service-host';
import { act, call, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { RANGES, type ChartDefinition } from '$lib/dashboards-host';
import { CHARTS_RANGE, chartsDefinitions, editedBindings, editedChart, nextMinor, scopedSelections, type Binding } from '$lib/service-charts';
import { Cards, type AnalyticsAsset, type CardTypes, type DashboardExecution } from 'wyrd-ai';
import { fail, redirect } from '@sveltejs/kit';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { loadSubjectSections } from '$lib/subject-host';
import type { Actions, PageServerLoad } from './$types';

/**
 * One exact Card version as this tenant's browser session. The URL must name
 * the exact kind, name and version; a missing or invalid one is a validation
 * problem with no read, never a latest-version lookup. The header's Card
 * read gates every other panel, so a denied or missing Card issues no
 * dependent read; only the selected tab's panels load. An Agent's overview
 * also reads each exact Prompt it references.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const query = Object.fromEntries(['kind', 'name', 'version', 'uid'].flatMap((key) => (url.searchParams.has(key) ? [[key, url.searchParams.get(key)]] : [])));
  const parsed = CardRefSchema.safeParse(query);
  if (!parsed.success) {
    const [issue] = parsed.error.issues;
    return { problem: wyrdProblem('validation', `The Card URL ${issue.path.join('.') || 'reference'}: ${issue.message}`) };
  }
  const cardRef = parsed.data;
  const kind = cardRef.kind;
  const tabs =
    kind === 'Prompt' ? PROMPT_TABS : kind === 'Verifier' ? VERIFIER_TABS : kind === 'Service' ? SERVICE_TABS : kind === 'Model' || kind === 'Data' ? SUBJECT_TABS : CARD_TABS;
  const tab = tabs.find((each) => each.id === url.searchParams.get('tab'))?.id ?? 'overview';
  const compare = url.searchParams.get('compare') ?? undefined;
  const session = locals.browserSession ?? reject('unauthenticated');
  // Reads the SDK has no method for, such as a Card by UID, go through this session's own `/v1` GET.
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const panel = (component: ComponentName, input: object) => loadPanel(component, input, context);

  const header = (await panel('CardHeader', { cardRef, tabs, tab })) as CardHeaderProps;
  if (header.result.state !== 'populated') return { cardRef, tab, compare, header };
  const one = { cardRef };
  const selection = serviceSelection(header.result.data.card, cardRef.version);
  if (tab === 'charts' && selection)
    return { cardRef, tab, compare, header, charts: await loadCharts(session, header.result.data.card, selection, url.searchParams.get('last'), request.signal) };
  if (tab === 'files') return { cardRef, tab, compare, header, files: (await panel('ArtifactTable', one)) as ArtifactTableProps };
  if (tab === 'yaml') return { cardRef, tab, compare, header, yaml: (await panel('CardFacts', { cardRef, yaml: true })) as CardFactsProps };
  // Only a Prompt compares versions field by field; every other kind's Versions tab lists the header's versions.
  if (tab === 'versions' && cardRef.kind !== 'Prompt') return { cardRef, tab, compare, header };
  if (tab === 'versions')
    return { cardRef, tab, compare, header, diff: (await panel('VersionDiff', compare ? { cardRef, otherVersion: compare } : one)) as VersionDiffProps | Problem };
  const [facts, relationships] = (await Promise.all([panel('CardFacts', one), panel('RelationshipList', one)])) as [CardFactsProps, RelationshipListProps];
  if (cardRef.kind === 'Verifier') {
    const [definition, runsOn] = (await Promise.all([panel('VerifierDefinition', one), panel('RunsOn', one)])) as [VerifierDefinitionProps, RunsOnProps];
    return { cardRef, tab, compare, header, facts, relationships, verifier: { definition, runsOn } };
  }
  if (cardRef.kind === 'Agent') {
    // An Agent's behaviour is its Prompts, so each exact Prompt it references is shown with it.
    const refs = relationships.result.state === 'populated' ? relationships.result.data.outbound.filter((each) => each.ref.kind === 'Prompt') : [];
    const prompts = (await Promise.all(refs.map((each) => panel('PromptMessages', { cardRef: each.ref })))) as PromptMessagesProps[];
    return { cardRef, tab, compare, header, facts, relationships, prompts };
  }
  if (selection)
    return { cardRef, tab, compare, header, facts, relationships, service: { selection, sections: await loadServiceSections(context, header.result.data.card, selection) } };
  if (cardRef.kind === 'Model' || cardRef.kind === 'Data') {
    const [subject, artifacts] = await Promise.all([loadSubjectSections(context, header.result.data.card), panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { cardRef, tab, compare, header, facts, relationships, subject, artifacts };
  }
  if (cardRef.kind !== 'Prompt') return { cardRef, tab, compare, header, facts, relationships };
  const [messages, variables, usedBy, diff] = (await Promise.all([
    panel('PromptMessages', one),
    panel('PromptVariables', one),
    panel('UsedBy', one),
    panel('VersionDiff', one)
  ])) as [PromptMessagesProps, PromptVariablesProps, UsedByProps, VersionDiffProps];
  return { cardRef, tab, compare, header, facts, relationships, prompt: { messages, variables, usedBy, diff } };
};

/** One `/v1` POST answered as JSON, or its refusal as the safe problem. */
const post = <T>(session: BrowserSession, path: string, body: unknown, signal: AbortSignal) =>
  settle(
    session.api('POST', path, body, signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as T;
    })
  );

/**
 * The Charts tab of one exact Service in one execution: the built-in and
 * declared charts, as unsaved definitions of at most 24 panels each, and the
 * family's most recently saved dashboard as viewed in this version. The
 * server resolves the Service and the range once, keeps only its population
 * at every scan, as this viewer, and runs each distinct read once under one
 * concurrency bound. The range is `last` when the toolbar offers it, else
 * the last 24 hours.
 */
async function loadCharts(session: BrowserSession, card: RegisteredCard, selection: ServiceSelection, last: string | null, signal: AbortSignal) {
  const range = last && (RANGES as readonly string[]).includes(last) ? last : CHARTS_RANGE;
  const selections = scopedSelections(range, selection.service.uid);
  const spec = card.spec as CardTypes.ServiceSpec;
  const [definition, ...batches] = chartsDefinitions(spec);
  const defined = await post<DashboardExecution>(session, '/analytics/dashboards/execute', { definition, batches, selections, family: true }, signal);
  const family = 'problem' in defined ? undefined : defined.family;
  return { range, selection, spec, defined, family: family?.asset ? { summary: family.asset.summary, execution: family } : undefined };
}

/**
 * A stored spec as a declaration: the server resolves every Card reference to
 * its uid, which a declaration must omit, so each reference drops it.
 */
function declarable(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(declarable);
  if (!value || typeof value !== 'object') return value;
  const entries = Object.entries(value).filter(([key]) => !(key === 'uid' && 'kind' in value && 'name' in value));
  return Object.fromEntries(entries.map(([key, each]) => [key, declarable(each)]));
}

/** One form field, trimmed. */
const field = (form: FormData, name: string) => String(form.get(name) ?? '').trim();

/** The chart the editor's fields describe, with `parameters` or the page binds its SQL uses. */
const chartOf = (form: FormData, parameters?: readonly Binding[]) =>
  editedChart({ sql: String(form.get('sql') ?? ''), type: field(form, 'type'), x: field(form, 'x'), y: field(form, 'y'), series: field(form, 'series'), mark: field(form, 'mark'), unit: field(form, 'unit') }, parameters);

export const actions: Actions = {
  /**
   * Save one new chart to this Service's family and place it on the family
   * dashboard in one request; the server creates that dashboard on the
   * family's first chart. Both are associated with the family, so the
   * server requires family Card write; a version-only principal is refused
   * and nothing is saved.
   */
  chart: (event) =>
    act(event, async (form, session) => {
      const family = { service_family: { name: field(form, 'service') } };
      const created = (await (
        await call(session, 'POST', '/analytics/assets', { title: field(form, 'title'), definition: { kind: 'chart', spec: chartOf(form) }, association: family, place_on_family_dashboard: true })
      ).json()) as AnalyticsAsset;
      return { done: `Saved “${created.title}” to the ${field(form, 'service')} family.` };
    }),
  /**
   * Edit one chart this Service version declares by registering the next
   * minor version with it changed; the edited version is never mutated. The
   * chart keeps its typed bindings while its SQL is unchanged; new SQL that
   * would drop a typed variable binding is refused and nothing registers.
   * The reader lands on the new version's Charts tab.
   */
  declare: (event) =>
    act(event, async (form, session) => {
      const ref = { kind: 'Service' as const, name: field(form, 'name'), version: field(form, 'version') };
      const next = nextMinor(ref.version);
      if (!next) return fail(400, { problem: safeProblem({ code: 'WYRD_SPEC_400_VALIDATION' }) });
      const index = Number(field(form, 'index'));
      const dir = await mkdtemp(join(tmpdir(), 'wyrd-service-charts-'));
      try {
        const cards = await Cards.connect({ client: session.client() });
        const card = await cards.get(ref);
        const spec = card.spec as CardTypes.ServiceSpec;
        const original = spec.charts?.[index];
        const parameters = editedBindings(original?.chart as ChartDefinition | undefined, String(form.get('sql') ?? ''));
        if (!original || !parameters)
          return fail(400, {
            problem: wyrdProblem('validation', original ? 'This chart binds typed variables; change its SQL in the Service declaration, where its bindings are declared.' : 'The edited chart is not declared by this version.')
          });
        const charts = (spec.charts ?? []).map((each, at) => (at === index ? { ...each, title: field(form, 'title') || each.title, chart: chartOf(form, parameters) } : each));
        const file = join(dir, 'service.yaml');
        // JSON is YAML: the declaration is the stored Card at the next version with this chart changed.
        await writeFile(file, JSON.stringify({ apiVersion: 'wyrd/v1', kind: 'Service', metadata: { name: ref.name, version: next, ...(card.metadata.labels ? { labels: card.metadata.labels } : {}) }, spec: declarable({ ...spec, charts }) }));
        await cards.declareFromPath(file);
      } catch (cause) {
        const problem = safeProblem(cause);
        return fail(problem.status, { problem });
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
      redirect(303, `${event.url.pathname}?${new URLSearchParams({ kind: 'Service', name: ref.name, version: next, tab: 'charts' })}`);
    })
};
