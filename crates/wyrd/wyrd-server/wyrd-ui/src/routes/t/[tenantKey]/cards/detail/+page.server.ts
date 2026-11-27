import {
  CardRefSchema,
  loadAgentPrompts,
  loadPanel,
  readCard,
  wyrdProblem,
  type AgentPromptsProps,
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
import { act, call, id, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { RANGES, addPanel, type ChartDefinition, type Dashboard } from '$lib/dashboards-host';
import { CHARTS_RANGE, chartsDefinitions, editedBindings, editedChart, nextMinor, scopedSelections, type Binding } from '$lib/service-charts';
import { Cards, type AnalyticsAsset, type AnalyticsAssetList, type CardTypes, type DashboardExecution } from 'wyrd-ai';
import { fail, redirect } from '@sveltejs/kit';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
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
  // The page of the overview's related-Card panel (UsedBy, RunsOn or an Agent's Prompts); absent is the first.
  const related = url.searchParams.get('related') ?? undefined;
  // The page of the Cards referencing this one in its Relationships; absent is the first.
  const inbound = url.searchParams.get('inbound') ?? undefined;
  const session = locals.browserSession ?? reject('unauthenticated');
  // Reads the SDK has no method for, such as a Card by UID, go through this session's own `/v1` GET.
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const panel = (component: ComponentName, input: object) => loadPanel(component, input, context);

  // The header lists versions after its Card read; every other panel needs only that read, so it starts once the Card is readable.
  const heading = panel('CardHeader', { cardRef, tabs, tab }) as Promise<CardHeaderProps>;
  const root = await readCard(cardRef, context);
  if (root.state !== 'populated') return { cardRef, tab, compare, header: await heading };
  const card = root.data;
  const one = { cardRef };
  const page = { cardRef, ...(related ? { cursor: related } : {}) };
  const selection = serviceSelection(card, cardRef.version);
  if (tab === 'charts' && selection) {
    const [header, charts] = await Promise.all([heading, loadCharts(session, card, selection, url.searchParams.get('last'), request.signal)]);
    return { cardRef, tab, compare, header, charts };
  }
  if (tab === 'files') {
    const [header, files] = await Promise.all([heading, panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { cardRef, tab, compare, header, files };
  }
  if (tab === 'yaml') {
    const [header, yaml] = await Promise.all([heading, panel('CardFacts', { cardRef, yaml: true }) as Promise<CardFactsProps>]);
    return { cardRef, tab, compare, header, yaml };
  }
  // Only a Prompt compares versions field by field; every other kind's Versions tab lists the header's versions.
  if (tab === 'versions' && cardRef.kind !== 'Prompt') return { cardRef, tab, compare, header: await heading };
  if (tab === 'versions') {
    const [header, diff] = await Promise.all([heading, panel('VersionDiff', compare ? { cardRef, otherVersion: compare } : one) as Promise<VersionDiffProps | Problem>]);
    return { cardRef, tab, compare, header, diff };
  }
  // The overview's panels run beside the header's version listing; an Agent's behaviour is its Prompts, so one page of them is shown with it.
  const relationships = panel('RelationshipList', { cardRef, ...(inbound ? { cursor: inbound } : {}) }) as Promise<RelationshipListProps>;
  const facts = panel('CardFacts', one) as Promise<CardFactsProps>;
  const base = async () => ({ cardRef, tab, compare, header: await heading, facts: await facts, relationships: await relationships });
  if (cardRef.kind === 'Agent') {
    const [shown, prompts] = await Promise.all([base(), loadAgentPrompts(page, context)]);
    return { ...shown, prompts };
  }
  if (cardRef.kind === 'Verifier') {
    const [shown, definition, runsOn] = await Promise.all([base(), panel('VerifierDefinition', one) as Promise<VerifierDefinitionProps>, panel('RunsOn', page) as Promise<RunsOnProps>]);
    return { ...shown, verifier: { definition, runsOn } };
  }
  if (selection) {
    const [shown, sections] = await Promise.all([base(), loadServiceSections(context, card, selection)]);
    return { ...shown, service: { selection, sections } };
  }
  if (cardRef.kind === 'Model' || cardRef.kind === 'Data') {
    const [shown, subject, artifacts] = await Promise.all([base(), loadSubjectSections(context, card), panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { ...shown, subject, artifacts };
  }
  if (cardRef.kind !== 'Prompt') return base();
  const [shown, messages, variables, usedBy, diff] = (await Promise.all([
    base(),
    panel('PromptMessages', one),
    panel('PromptVariables', one),
    panel('UsedBy', page),
    panel('VersionDiff', one)
  ])) as [Awaited<ReturnType<typeof base>>, PromptMessagesProps, PromptVariablesProps, UsedByProps, VersionDiffProps];
  return { ...shown, prompt: { messages, variables, usedBy, diff } };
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
 * The Charts tab of one exact Service: the built-in and declared charts run
 * as unsaved definitions of at most 24 panels each, normally one, concurrent
 * with one list of the family's saved dashboards as viewed in this version,
 * whose family dashboard runs as soon as the list answers. Every execution
 * is scoped to this exact Service, so the server keeps only its population
 * at every scan, as this viewer. The range is `last` when the toolbar
 * offers it, else the last 24 hours. A later batch's refusal is reported as
 * `declaredProblem` beside the charts it held.
 */
async function loadCharts(session: BrowserSession, card: RegisteredCard, selection: ServiceSelection, last: string | null, signal: AbortSignal) {
  const range = last && (RANGES as readonly string[]).includes(last) ? last : CHARTS_RANGE;
  const selections = scopedSelections(range, selection.service.uid);
  const spec = card.spec as CardTypes.ServiceSpec;
  const listed = settle(
    session.api('GET', `/analytics/assets?${new URLSearchParams({ kind: 'dashboard', service_uid: selection.service.uid })}`, undefined, signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as AnalyticsAssetList;
    })
  );
  const batches = Promise.all(chartsDefinitions(spec).map((definition) => post<DashboardExecution>(session, '/analytics/dashboards/execute', { definition, selections }, signal)));
  const familyRun = listed.then(async (list) => {
    const family = 'problem' in list ? undefined : list.assets.find((asset) => !asset.archived_at);
    return { list, family, saved: family ? await post<DashboardExecution>(session, `/analytics/dashboards/${id(family.id)}/execute`, { selections }, signal) : undefined };
  });
  const [[first, ...rest], { list, family, saved }] = await Promise.all([batches, familyRun]);
  const defined = 'problem' in first ? first : { ...first, panels: [...first.panels, ...rest.flatMap((each) => ('problem' in each ? [] : each.panels))] };
  const declaredProblem = rest.flatMap((each) => ('problem' in each ? [each.problem] : []))[0];
  return { range, selection, spec, defined, declaredProblem, family: family ? { summary: family, execution: saved } : undefined, listProblem: 'problem' in list ? list.problem : undefined };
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
   * dashboard, creating that dashboard on its first chart. Both are
   * associated with the family, so the server requires family Card write;
   * a version-only principal is refused and nothing is saved.
   */
  chart: (event) =>
    act(event, async (form, session) => {
      const family = { service_family: { name: field(form, 'service') } };
      const created = (await (await call(session, 'POST', '/analytics/assets', { title: field(form, 'title'), definition: { kind: 'chart', spec: chartOf(form) }, association: family })).json()) as AnalyticsAsset;
      const pinned = { id: created.summary.id, revision: created.revision };
      const dashboardId = field(form, 'dashboard');
      if (dashboardId) {
        const current = (await (await call(session, 'GET', `/analytics/assets/${id(dashboardId)}`)).json()) as AnalyticsAsset;
        const spec = current.definition.spec as Dashboard;
        await call(session, 'PUT', `/analytics/assets/${id(dashboardId)}`, {
          base_revision: current.revision,
          title: current.title,
          definition: { kind: 'dashboard', spec: { ...spec, panels: addPanel(spec.panels, pinned) } }
        });
      } else {
        await call(session, 'POST', '/analytics/assets', {
          title: `${field(form, 'service')} charts`,
          definition: { kind: 'dashboard', spec: { default_range: { last: CHARTS_RANGE }, panels: addPanel([], pinned) } },
          association: family
        });
      }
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
      const dir = mkdtempSync(join(tmpdir(), 'wyrd-service-charts-'));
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
        writeFileSync(file, JSON.stringify({ apiVersion: 'wyrd/v1', kind: 'Service', metadata: { name: ref.name, version: next, ...(card.metadata.labels ? { labels: card.metadata.labels } : {}) }, spec: declarable({ ...spec, charts }) }));
        await cards.declareFromPath(file);
      } catch (cause) {
        const problem = safeProblem(cause);
        return fail(problem.status, { problem });
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
      redirect(303, `${event.url.pathname}?${new URLSearchParams({ kind: 'Service', name: ref.name, version: next, tab: 'charts' })}`);
    })
};
