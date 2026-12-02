import {
  CARD_KINDS,
  CardRefSchema,
  loadAgentPrompts,
  loadPanel,
  readCard,
  readVersions,
  resolveRange,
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
import { CARD_TABS, PROMPT_TABS, SERVICE_TABS, SUBJECT_TABS, VERIFIER_TABS, readDetail } from '$lib/cards-host';
import { SERVICE_WINDOW, serviceBindings, serviceSelection, type ServiceSelection } from '$lib/service-host';
import { act, call, id, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { RANGES, type ChartDefinition } from '$lib/dashboards-host';
import { CHARTS_RANGE, declaredDefinitions, editedBindings, editedChart, familySelections, nextMinor, startersDefinition, type Binding } from '$lib/service-charts';
import { Cards, type AnalyticsAsset, type CardTypes, type DashboardExecution } from 'wyrd-ai';
import { fail, redirect } from '@sveltejs/kit';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { subjectRanges } from '$lib/subject-host';
import type { Actions, PageServerLoad } from './$types';

/** The kinds of referencing Cards a page's Relationships lists, when another panel already lists the rest. */
const OTHER_INBOUND: Partial<Record<RegisteredCard['kind'], readonly RegisteredCard['kind'][]>> = {
  // A Prompt's Used by lists its Agents.
  Prompt: CARD_KINDS.filter((kind) => kind !== 'Agent'),
  // A Verifier's Runs on lists the Agents and Services binding it.
  Verifier: CARD_KINDS.filter((kind) => kind !== 'Agent' && kind !== 'Service')
};

/**
 * One exact Card version as this tenant's browser session. The URL must name
 * the exact kind, name and version; a missing or invalid one is a validation
 * problem with no read, never a latest-version lookup. The header's Card
 * read gates every other panel, so a denied or missing Card issues no
 * dependent read; only the selected tab's panels load. Versions are read one
 * server-ordered page at a time, only for an open chooser or the Versions
 * tab; a Prompt's counterpart only once the reader chose one. Overview reads
 * no telemetry or results: those are links to Observe and Verify.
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
  const state = readDetail(url.searchParams);
  const tab = tabs.find((each) => each.id === state.tab)?.id ?? 'overview';
  const session = locals.browserSession ?? reject('unauthenticated');
  // Reads the SDK has no method for, such as a Card by UID, go through this session's own `/v1` GET.
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const panel = (component: ComponentName, input: object) => loadPanel(component, input, context);

  // The header shares the Card read; every other panel needs only that read, so it starts once the Card is readable.
  const heading = panel('CardHeader', { cardRef, tabs, tab, ...(state.chooser ? { chooser: state.chooser } : {}) }) as Promise<CardHeaderProps>;
  const root = await readCard(cardRef, context);
  if (root.state !== 'populated') return { cardRef, tab, state, header: await heading };
  const card = root.data;
  const one = { cardRef };
  const page = { cardRef, ...(state.related ? { cursor: state.related } : {}) };
  const selection = serviceSelection(card, cardRef.version);
  if (tab === 'charts' && selection) {
    const [header, charts] = await Promise.all([heading, loadCharts(session, card, selection, url.searchParams.get('last'), request.signal)]);
    return { cardRef, tab, state, header, charts };
  }
  if (tab === 'files') {
    const [header, files] = await Promise.all([heading, panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { cardRef, tab, state, header, files };
  }
  if (tab === 'yaml') {
    const [header, yaml] = await Promise.all([heading, panel('CardFacts', { cardRef, yaml: true }) as Promise<CardFactsProps>]);
    return { cardRef, tab, state, header, yaml };
  }
  // Only a Prompt compares versions field by field; every other kind's Versions tab is one page of the family's versions.
  if (tab === 'versions' && cardRef.kind !== 'Prompt') {
    const [header, versions] = await Promise.all([heading, readVersions({ kind: card.kind, name: card.metadata.name }, state.versions, context)]);
    return { cardRef, tab, state, header, versions };
  }
  if (tab === 'versions') {
    const compared = state.compare ? { otherVersion: state.compare, ...(state.compareUid ? { otherUid: state.compareUid } : {}) } : {};
    const [header, diff] = await Promise.all([heading, panel('VersionDiff', { cardRef, ...(state.versions ? { cursor: state.versions } : {}), ...compared }) as Promise<VersionDiffProps | Problem>]);
    return { cardRef, tab, state, header, diff };
  }
  const kinds = OTHER_INBOUND[cardRef.kind];
  const relationships = panel('RelationshipList', { cardRef, ...(state.inbound ? { cursor: state.inbound } : {}), ...(kinds ? { kinds } : {}) }) as Promise<RelationshipListProps>;
  const facts = panel('CardFacts', one) as Promise<CardFactsProps>;
  const base = async () => ({ cardRef, tab, state, header: await heading, facts: await facts, relationships: await relationships });
  if (cardRef.kind === 'Agent') {
    const [shown, prompts] = await Promise.all([base(), loadAgentPrompts(page, context)]);
    return { ...shown, prompts };
  }
  if (cardRef.kind === 'Verifier') {
    const [shown, definition, runsOn] = await Promise.all([base(), panel('VerifierDefinition', one) as Promise<VerifierDefinitionProps>, panel('RunsOn', page) as Promise<RunsOnProps>]);
    return { ...shown, verifier: { definition, runsOn } };
  }
  if (selection) return { ...(await base()), service: { selection, bindings: serviceBindings(card), range: resolveRange({ last: SERVICE_WINDOW }) } };
  if (cardRef.kind === 'Model' || cardRef.kind === 'Data') {
    const [shown, artifacts] = await Promise.all([base(), panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { ...shown, artifacts, ...(cardRef.kind === 'Model' ? { ranges: subjectRanges() } : {}) };
  }
  if (cardRef.kind !== 'Prompt') return base();
  const [shown, messages, variables, usedBy] = (await Promise.all([base(), panel('PromptMessages', one), panel('PromptVariables', one), panel('UsedBy', page)])) as [
    Awaited<ReturnType<typeof base>>,
    PromptMessagesProps,
    PromptVariablesProps,
    UsedByProps
  ];
  return { ...shown, prompt: { messages, variables, usedBy } };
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
 * The Charts tab of one Service: every chart runs in the family of its
 * recorded name, so the server keeps only rows recorded under that name, in
 * every version, at every scan, as this viewer. One execution runs the
 * charts this exact version declares, as unsaved definitions of at most 24
 * panels each, and the family's saved dashboard. Only when the family has
 * saved none does a second execution run the four starters in its place; a
 * saved layout, empty included, replaces them and they never run. A refused
 * execution is the tab's problem, never proof that no layout is saved. The
 * range is `last` when the toolbar offers it, else the last 24 hours.
 */
async function loadCharts(session: BrowserSession, card: RegisteredCard, selection: ServiceSelection, last: string | null, signal: AbortSignal) {
  const range = last && (RANGES as readonly string[]).includes(last) ? last : CHARTS_RANGE;
  const selections = familySelections(range, selection.service.ref.name);
  const spec = card.spec as CardTypes.ServiceSpec;
  const [definition, ...batches] = declaredDefinitions(spec);
  const execute = (body: object) => post<DashboardExecution>(session, '/analytics/dashboards/execute', { ...body, selections, family: true }, signal);
  const defined = await execute({ definition, batches });
  const shown = { range, selection, spec, defined };
  if ('problem' in defined) return shown;
  if (defined.family?.asset) return { ...shown, family: defined.family };
  const starters = await execute({ definition: startersDefinition() });
  // A layout saved between the two reads replaces the starters it now customizes.
  if (!('problem' in starters) && starters.family?.asset) return { ...shown, family: starters.family };
  return { ...shown, starters };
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

/** One form field parsed as JSON; undefined when it is not JSON. */
function json(form: FormData, name: string): unknown {
  try {
    return JSON.parse(String(form.get(name) ?? ''));
  } catch {
    return undefined;
  }
}

/** The refusal of a layout field that is not a definition. */
const invalidDefinition = () => fail(400, { problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) });

/** The chart the editor's fields describe, with `parameters` or the page binds its SQL uses. */
const chartOf = (form: FormData, parameters?: readonly Binding[]) =>
  editedChart({ sql: String(form.get('sql') ?? ''), type: field(form, 'type'), x: field(form, 'x'), y: field(form, 'y'), series: field(form, 'series'), mark: field(form, 'mark'), unit: field(form, 'unit') }, parameters);

export const actions: Actions = {
  /**
   * Save this Service family's chart layout with one chart removed, as the
   * page computed it. The family's first change creates its dashboard from
   * the starters it showed; a later one revises the saved dashboard on top
   * of the revision the page showed, so a layout saved meanwhile refuses it
   * and nothing is saved. Removing every chart saves an empty layout, which
   * stays empty. Either save requires family Card write.
   */
  layout: (event) =>
    act(event, async (form, session) => {
      const spec = json(form, 'definition');
      if (spec === undefined) return invalidDefinition();
      const service = field(form, 'service');
      const definition = { kind: 'dashboard', spec };
      const dashboard = field(form, 'dashboard');
      if (dashboard) await call(session, 'PUT', `/analytics/assets/${id(dashboard)}`, { base_revision: Number(field(form, 'base_revision')), title: field(form, 'title'), definition });
      else await call(session, 'POST', '/analytics/assets', { title: `${service} charts`, definition, association: { service_family: { name: service } } });
      return { done: `Removed “${field(form, 'removed')}” from the ${service} family's charts.` };
    }),
  /**
   * Save one new chart to this Service's family and place it on the family
   * dashboard in one request; the server creates that dashboard on the
   * family's first chart. While the family shows its starters, they are
   * saved as its layout first, so the new chart joins them rather than
   * replacing them; if placing the chart then fails, the saved starters
   * look as they did. Both are associated with the family, so the server
   * requires family Card write; a version-only principal is refused and
   * nothing is saved.
   */
  chart: (event) =>
    act(event, async (form, session) => {
      const family = { service_family: { name: field(form, 'service') } };
      if (form.has('starters')) {
        const starters = json(form, 'starters');
        if (starters === undefined) return invalidDefinition();
        await call(session, 'POST', '/analytics/assets', { title: `${field(form, 'service')} charts`, definition: { kind: 'dashboard', spec: starters }, association: family });
      }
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
