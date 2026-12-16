/**
 * One exact Card version: breadcrumb, header, then the selected tab. Every
 * Card has Overview (facts and relationships), Files and YAML; an Agent shows
 * each exact Prompt it references; a Prompt adds its authored definition,
 * variables and using Agents, with an explicit version comparison on its own
 * tab; a Verifier's overview is its declared graph and where that version
 * runs; a Service, Model or Data Card shows what it declares. The URL holds
 * the exact reference, tab, open version chooser, pages and comparison, so
 * every navigation keeps the selected version until the reader picks another.
 */
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { useMemo, useState } from 'react';
import { Link, data as answer, redirect, useLoaderData, useLocation, useNavigate, useNavigation, useOutletContext, type ActionFunctionArgs, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { Cards, type AnalyticsAsset, type CardTypes, type DashboardExecution } from 'wyrd-ai';
import type { ActionIntent, ActionState, CardRef, Loaded } from 'wyrd-ai-ui/contract';
import type { CardRelationship, VersionPage } from 'wyrd-ai-ui/cards';
import {
  CARD_KINDS,
  CardRefSchema,
  loadAgentPrompts,
  loadPanel,
  readCard,
  readVersions,
  resolveRange,
  validateIntent,
  wyrdProblem,
  type AbsoluteRange,
  type ArtifactTableProps,
  type CardFactsProps,
  type CardHeaderProps,
  type ComponentName,
  type ComponentProps,
  type Problem,
  type PromptMessagesProps,
  type PromptVariablesProps,
  type RegisteredCard,
  type RelationshipListProps,
  type RunsOnProps,
  type UsedByProps,
  type VerifierDefinitionProps,
  type VersionDiffProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { CARD_TABS, PROMPT_TABS, SERVICE_TABS, SUBJECT_TABS, VERIFIER_TABS, readDetail, writeDetail, type DetailState } from '$lib/cards-host';
import { experimentExecutor, experimentPage, nextExperimentState, readExperimentState, writeExperimentState } from '$lib/experiment-host';
import { RANGES, type ChartDefinition } from '$lib/dashboards-host';
import { call, id, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { CHARTS_RANGE, declaredDefinitions, editedBindings, editedChart, familySelections, nextMinor, startersDefinition, type Binding } from '$lib/service-charts';
import { SERVICE_WINDOW, serviceBindings, serviceSelection, type ServiceBinding, type ServiceSelection } from '$lib/service-host';
import { subjectRanges, type SubjectRanges } from '$lib/subject-host';
import { CardHeader } from '~/components/cards/CardHeader';
import { CardFacts, CardFiles, PromptMessages, PromptVariables, RelationshipList, RunsOn, UsedBy, VerifierDefinition, VersionDiff, VersionList, unsettled, type ExtraFact } from '~/components/cards/CardPanels';
import { ServiceDeclared, ServiceOverview, SubjectOverview } from '~/components/cards/KindViews';
import { ServiceCharts, type ChartsActed, type ServiceChartsData } from '~/components/cards/ServiceCharts';
import { Crumbs } from '~/components/Crumbs';
import { ExperimentWorkspace } from '~/components/experiments/ExperimentWorkspace';
import type { ShellContext } from '~/components/Shell';
import { BODY, CONTROL, LINK, MONO, ProblemNotice } from '~/components/repositories/parts';
import { EmptyState, cn } from '~/components/ui/primitives';
import { requireTenantSession, tenantAction } from '~/server/session';

/** A link drawn as the primary `Button`: the header's one primary action. */
const PRIMARY =
  'inline-flex h-8 items-center gap-1.5 rounded-[2px] bg-[var(--declare-fill)] px-3 text-[13px] font-semibold whitespace-nowrap text-[var(--declare-ink)] no-underline hover:opacity-90 focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';
/** One stacked column of the Overview. */
const COLUMN = 'flex min-w-0 flex-col gap-4';

/** What the page read: the exact reference and header, then only the selected tab's panels. */
interface DetailData {
  readonly tenantKey: string;
  readonly problem?: Problem;
  readonly cardRef?: CardRef;
  readonly tab?: string;
  readonly state?: DetailState;
  readonly header?: CardHeaderProps;
  readonly charts?: ServiceChartsData;
  readonly files?: ArtifactTableProps;
  readonly yaml?: CardFactsProps;
  readonly versions?: Loaded<VersionPage>;
  readonly diff?: VersionDiffProps | Problem;
  readonly facts?: CardFactsProps;
  readonly relationships?: RelationshipListProps;
  readonly prompts?: Awaited<ReturnType<typeof loadAgentPrompts>>;
  readonly verifier?: { readonly definition: VerifierDefinitionProps; readonly runsOn: RunsOnProps };
  readonly service?: { readonly selection: ServiceSelection; readonly bindings: readonly ServiceBinding[]; readonly range: AbsoluteRange };
  readonly artifacts?: ArtifactTableProps;
  readonly ranges?: SubjectRanges;
  readonly prompt?: { readonly messages: PromptMessagesProps; readonly variables: PromptVariablesProps; readonly usedBy: UsedByProps };
  readonly experiment?: boolean;
  /** The signed-in principal this page was read as; the shell's Recent follows it. */
  readonly viewer?: string;
}

/** The kinds of referencing Cards a page's Relationships lists, when another panel already lists the rest. */
const OTHER_INBOUND: Partial<Record<RegisteredCard['kind'], readonly RegisteredCard['kind'][]>> = {
  // A Prompt's Used by lists its Agents.
  Prompt: CARD_KINDS.filter((kind) => kind !== 'Agent'),
  // A Verifier's Runs on lists the Agents and Services binding it.
  Verifier: CARD_KINDS.filter((kind) => kind !== 'Agent' && kind !== 'Service'),
};

/**
 * One exact Card version as this tenant's browser session. The URL must name
 * the exact kind, name and version; a missing or invalid one is a validation
 * problem with no read, never a latest-version lookup. The header's Card
 * read gates every other panel, so a denied or missing Card issues no
 * dependent read; only the selected tab's panels load. Versions are read one
 * server-ordered page at a time, only for an open chooser or the Versions
 * tab; a Prompt's counterpart only once the reader chose one. Overview reads
 * no telemetry or results: those are links to Observe and Verify. An
 * Experiment's Runs tab is its workspace, which issues its own bounded reads.
 */
export async function loader({ params, request }: LoaderFunctionArgs): Promise<DetailData> {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const query = Object.fromEntries(['kind', 'name', 'version', 'uid'].flatMap((key) => (url.searchParams.has(key) ? [[key, url.searchParams.get(key)]] : [])));
  const parsed = CardRefSchema.safeParse(query);
  if (!parsed.success) {
    const [issue] = parsed.error.issues;
    return { tenantKey, problem: wyrdProblem('validation', `The Card URL ${issue.path.join('.') || 'reference'}: ${issue.message}`) };
  }
  const cardRef = parsed.data;
  const kind = cardRef.kind;
  // A Service, Model or Data page's own tabs gain Files before YAML. An Experiment's Runs carry its files, so its page has Runs, Versions and YAML.
  const withFiles = (own: typeof SERVICE_TABS | typeof SUBJECT_TABS) => [...own.slice(0, -1), CARD_TABS[1], CARD_TABS[2]];
  const tabs =
    kind === 'Prompt'
      ? PROMPT_TABS
      : kind === 'Verifier'
        ? VERIFIER_TABS
        : kind === 'Service'
          ? withFiles(SERVICE_TABS)
          : kind === 'Model' || kind === 'Data'
            ? withFiles(SUBJECT_TABS)
            : kind === 'Experiment'
              ? [{ id: 'overview', label: 'Runs' }, SUBJECT_TABS[1], SUBJECT_TABS[2]]
              : CARD_TABS;
  const state = readDetail(url.searchParams);
  const tab = tabs.find((each) => each.id === state.tab)?.id ?? 'overview';
  // Reads the SDK has no method for, such as a Card by UID, go through this session's own `/v1` GET.
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal };
  /** One panel's props. Input the catalog refuses, such as an invalid page cursor, is that panel's error state, so it says the validation problem. */
  const panel = async <C extends ComponentName>(component: C, input: object): Promise<ComponentProps[C]> => {
    const props = await loadPanel(component, input, context);
    return ('code' in props ? { input, result: { state: 'error', problem: props } } : props) as ComponentProps[C];
  };
  const shown = { tenantKey, viewer: session.principalId, cardRef, tab, state };

  // The header shares the Card read; every other panel needs only that read, so it starts once the Card is readable.
  const heading = panel('CardHeader', { cardRef, tabs, tab, ...(state.chooser ? { chooser: state.chooser } : {}) });
  const root = await readCard(cardRef, context);
  if (root.state !== 'populated') return { ...shown, header: await heading };
  const card = root.data;
  const one = { cardRef };
  const page = { cardRef, ...(state.related ? { cursor: state.related } : {}) };
  const selection = serviceSelection(card, cardRef.version);
  if (tab === 'charts' && selection) {
    const [header, charts] = await Promise.all([heading, loadCharts(session, card, selection, url.searchParams.get('last'), request.signal)]);
    return { ...shown, header, charts };
  }
  if (tab === 'files') {
    const [header, files] = await Promise.all([heading, panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { ...shown, header, files };
  }
  if (tab === 'yaml') {
    const [header, yaml] = await Promise.all([heading, panel('CardFacts', { cardRef, yaml: true }) as Promise<CardFactsProps>]);
    return { ...shown, header, yaml };
  }
  // Only a Prompt compares versions field by field; every other kind's Versions tab is one page of the family's versions.
  if (tab === 'versions' && kind !== 'Prompt') {
    const [header, versions] = await Promise.all([heading, readVersions({ kind: card.kind, name: card.metadata.name }, state.versions, context)]);
    return { ...shown, header, versions };
  }
  if (tab === 'versions') {
    const compared = state.compare ? { otherVersion: state.compare, ...(state.compareUid ? { otherUid: state.compareUid } : {}) } : {};
    const [header, diff] = await Promise.all([heading, loadPanel('VersionDiff', { cardRef, ...(state.versions ? { cursor: state.versions } : {}), ...compared }, context) as Promise<VersionDiffProps | Problem>]);
    return { ...shown, header, diff };
  }
  if (kind === 'Experiment') return { ...shown, header: await heading, experiment: true };
  const kinds = OTHER_INBOUND[kind];
  const relationships = panel('RelationshipList', { cardRef, ...(state.inbound ? { cursor: state.inbound } : {}), ...(kinds ? { kinds } : {}) }) as Promise<RelationshipListProps>;
  const facts = panel('CardFacts', one) as Promise<CardFactsProps>;
  const base = async () => ({ ...shown, header: await heading, facts: await facts, relationships: await relationships });
  if (kind === 'Agent') {
    const [overview, prompts] = await Promise.all([base(), loadAgentPrompts(page, context)]);
    return { ...overview, prompts };
  }
  if (kind === 'Verifier') {
    const [overview, definition, runsOn] = await Promise.all([base(), panel('VerifierDefinition', one) as Promise<VerifierDefinitionProps>, panel('RunsOn', page) as Promise<RunsOnProps>]);
    return { ...overview, verifier: { definition, runsOn } };
  }
  if (selection) return { ...(await base()), service: { selection, bindings: serviceBindings(card), range: resolveRange({ last: SERVICE_WINDOW }) } };
  if (kind === 'Model' || kind === 'Data') {
    const [overview, artifacts] = await Promise.all([base(), panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { ...overview, artifacts, ...(kind === 'Model' ? { ranges: subjectRanges() } : {}) };
  }
  if (kind !== 'Prompt') return base();
  const [overview, messages, variables, usedBy] = await Promise.all([
    base(),
    panel('PromptMessages', one) as Promise<PromptMessagesProps>,
    panel('PromptVariables', one) as Promise<PromptVariablesProps>,
    panel('UsedBy', page) as Promise<UsedByProps>,
  ]);
  return { ...overview, prompt: { messages, variables, usedBy } };
}

/** One `/v1` POST answered as JSON, or its refusal as the safe problem. */
const post = <T,>(session: BrowserSession, path: string, body: unknown, signal: AbortSignal) =>
  settle(
    session.api('POST', path, body, signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as T;
    }),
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
async function loadCharts(session: BrowserSession, card: RegisteredCard, selection: ServiceSelection, last: string | null, signal: AbortSignal): Promise<ServiceChartsData> {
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

/** A refusal this page answers itself, under the problem's status; nothing was changed. */
const refusal = (problem: ReturnType<typeof safeProblem>) => answer<ChartsActed>({ problem }, { status: problem.status });
/** The refusal of a layout field that is not a definition. */
const invalidDefinition = () => refusal(safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }));

/** The chart the editor's fields describe, with `parameters` or the page binds its SQL uses. */
const chartOf = (form: FormData, parameters?: readonly Binding[]) =>
  editedChart({ sql: String(form.get('sql') ?? ''), type: field(form, 'type'), x: field(form, 'x'), y: field(form, 'y'), series: field(form, 'series'), mark: field(form, 'mark'), unit: field(form, 'unit') }, parameters);

/**
 * The Charts tab's form actions, chosen by `intent`, each as this session
 * from this origin. `layout` saves the family's chart layout with one chart
 * removed: the family's first change creates its dashboard from the starters
 * it showed, a later one revises the saved dashboard on the revision the page
 * showed, so a layout saved meanwhile refuses it. `chart` saves one new chart
 * to the family and places it on the family dashboard in one request, saving
 * the shown starters first so the chart joins them. Both need family Card
 * write. `declare` edits a declared chart by registering the next minor
 * version with it changed; the edited version is never mutated, and new SQL
 * that would drop a typed variable binding is refused with nothing
 * registered. The reader lands on the new version's Charts tab.
 */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session, url): Promise<ChartsActed | ReturnType<typeof refusal>> => {
    const service = field(form, 'service');
    const family = { service_family: { name: service } };
    switch (field(form, 'intent')) {
      case 'layout': {
        const spec = json(form, 'definition');
        if (spec === undefined) return invalidDefinition();
        const definition = { kind: 'dashboard', spec };
        const dashboard = field(form, 'dashboard');
        if (dashboard) await call(session, 'PUT', `/analytics/assets/${id(dashboard)}`, { base_revision: Number(field(form, 'base_revision')), title: field(form, 'title'), definition });
        else await call(session, 'POST', '/analytics/assets', { title: `${service} charts`, definition, association: family });
        return { done: `Removed “${field(form, 'removed')}” from the ${service} family's charts.` };
      }
      case 'chart': {
        if (form.has('starters')) {
          const starters = json(form, 'starters');
          if (starters === undefined) return invalidDefinition();
          await call(session, 'POST', '/analytics/assets', { title: `${service} charts`, definition: { kind: 'dashboard', spec: starters }, association: family });
        }
        const created = (await (
          await call(session, 'POST', '/analytics/assets', { title: field(form, 'title'), definition: { kind: 'chart', spec: chartOf(form) }, association: family, place_on_family_dashboard: true })
        ).json()) as AnalyticsAsset;
        return { done: `Saved “${created.title}” to the ${service} family.` };
      }
      case 'declare': {
        const ref = { kind: 'Service' as const, name: field(form, 'name'), version: field(form, 'version') };
        const next = nextMinor(ref.version);
        if (!next) return refusal(safeProblem({ code: 'WYRD_SPEC_400_VALIDATION' }));
        const index = Number(field(form, 'index'));
        const dir = await mkdtemp(join(tmpdir(), 'wyrd-service-charts-'));
        try {
          const cards = await Cards.connect({ client: session.client() });
          const card = await cards.get(ref);
          const spec = card.spec as CardTypes.ServiceSpec;
          const original = spec.charts?.[index];
          const parameters = editedBindings(original?.chart as ChartDefinition | undefined, String(form.get('sql') ?? ''));
          if (!original || !parameters)
            return answer<ChartsActed>(
              { problem: wyrdProblem('validation', original ? 'This chart binds typed variables; change its SQL in the Service declaration, where its bindings are declared.' : 'The edited chart is not declared by this version.') },
              { status: 400 },
            );
          const charts = (spec.charts ?? []).map((each, at) => (at === index ? { ...each, title: field(form, 'title') || each.title, chart: chartOf(form, parameters) } : each));
          const file = join(dir, 'service.yaml');
          // JSON is YAML: the declaration is the stored Card at the next version with this chart changed.
          await writeFile(file, JSON.stringify({ apiVersion: 'wyrd/v1', kind: 'Service', metadata: { name: ref.name, version: next, ...(card.metadata.labels ? { labels: card.metadata.labels } : {}) }, spec: declarable({ ...spec, charts }) }));
          await cards.declareFromPath(file);
        } catch (cause) {
          return refusal(safeProblem(cause));
        } finally {
          await rm(dir, { recursive: true, force: true });
        }
        throw redirect(`${url.pathname}?${new URLSearchParams({ kind: 'Service', name: ref.name, version: next, tab: 'charts' })}`, 303);
      }
      default:
        return refusal(safeProblem({ code: 'WYRD_SPEC_400_VALIDATION' }));
    }
  });
}

const CARD_OWN_TABS = new Set(['files', 'yaml', 'versions']);

/**
 * Navigating inside an Experiment workspace (switching Experiment tabs,
 * selecting/comparing Runs, paging, filtering, or opening artifacts) never
 * re-runs the Card detail loader: the workspace owns its own closed reads.
 */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  const cur = currentUrl.searchParams;
  const nxt = nextUrl.searchParams;
  if (
    cur.get('kind') === 'Experiment' &&
    nxt.get('kind') === 'Experiment' &&
    cur.get('name') === nxt.get('name') &&
    cur.get('version') === nxt.get('version') &&
    cur.get('uid') === nxt.get('uid') &&
    !cur.has('chooser') &&
    !nxt.has('chooser') &&
    !CARD_OWN_TABS.has(cur.get('tab') ?? '') &&
    !CARD_OWN_TABS.has(nxt.get('tab') ?? '')
  ) {
    return false;
  }
  return defaultShouldRevalidate;
}

export const meta = ({ data }: { data?: DetailData }) => [{ title: `${data?.cardRef ? `${data.cardRef.name}@${data.cardRef.version}` : 'Card'} · Cards · Wyrd` }];

export default function TenantCardsDetail() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const here = useLocation();
  const going = useNavigation().location;
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const [actions, setActions] = useState<Record<string, ActionState>>({});
  /** The tenant shell, when this page renders inside it: it keeps the Run this page loaded in Recent, under the viewer the workspace's reads answered as. */
  const shell = useOutletContext<ShellContext | undefined>();
  const viewerSeen = shell?.viewerSeen;
  const expExecutor = useMemo(() => experimentExecutor(data.tenantKey, viewerSeen), [data.tenantKey, viewerSeen]);
  const { cardRef, state, header } = data;
  const card = header?.result.state === 'populated' ? header.result.data.card : undefined;
  /** The exact Card shown, by the UID its records and executions carry. */
  const uid = card?.metadata.uid ?? undefined;
  /** A Prompt records no telemetry; its primary action opens the first Agent that uses it. */
  const agent = data.prompt?.usedBy.result.state === 'populated' ? data.prompt.usedBy.result.data.users[0] : undefined;

  /**
   * The edge names a Service, Model or Data page gives its relationships:
   * declared components, the Service a component belongs to, and the
   * Verifiers a Service or Model declares. A Verifier referencing a Data
   * Card keeps the direction: the reference alone does not say its role.
   */
  function relationshipLabel(direction: 'references' | 'used by', relationship: CardRelationship) {
    const kind = cardRef?.kind;
    if (kind !== 'Service' && kind !== 'Model' && kind !== 'Data') return undefined;
    if (relationship.ref.kind === 'Verifier') return kind === 'Data' && direction === 'used by' ? undefined : 'verified by';
    if (direction === 'references' && relationship.alias) return 'component';
    if (direction === 'used by' && relationship.ref.kind === 'Service') return 'component of';
    return undefined;
  }

  /** The declared facts a Model or Data page's Metadata shows before the server-managed ones. */
  function declaredFacts(): ExtraFact[] {
    if (card?.kind === 'Model') {
      const spec = card.spec as CardTypes.ModelSpec;
      const version = (spec.interface.meta as { framework_version?: string }).framework_version;
      return [
        ['interface', `${spec.interface.kind}${version ? ` ${version}` : ''}`],
        ['task', spec.task_type],
      ];
    }
    if (card?.kind === 'Data') {
      const { stats, interface: declared } = card.spec as CardTypes.DataSpec;
      const stat = (value: number | null | undefined) => (value === null || value === undefined ? undefined : `${value.toLocaleString('en-US')} · spec.stats`);
      const compression = (declared.meta as { compression?: string } | undefined)?.compression;
      const files = data.artifacts?.result.state === 'populated' ? data.artifacts.result.data.map((file) => file.relative_path).join(', ') : undefined;
      return [
        ['interface', `${declared.kind}${compression ? ` · ${compression}` : ''}`],
        ['rows', stat(stats.row_count)],
        ['columns', stat(stats.col_count)],
        ['bytes', stat(stats.byte_count)],
        ['sha256', stats.sha256 ?? undefined, true],
        ['artifact', files],
      ];
    }
    return [];
  }

  /** The server-managed Metadata rows a Model or Data page's design names; every page else shows them all. */
  const metadataRows = cardRef?.kind === 'Model' ? ['spec hash', 'updated'] : cardRef?.kind === 'Data' ? [] : undefined;

  /** Navigating to another version clears this version's content until the new one loads. */
  const next = going && going.pathname === here.pathname && cardRef ? new URLSearchParams(going.search) : undefined;
  const switching = !!next && (['kind', 'name', 'version'] as const).some((key) => next.get(key) !== cardRef?.[key]);

  /**
   * The URL of each navigation `component` offers: another exact version or
   * Card, a tab, a version or related-Card page, or a Prompt comparison. A
   * version resets the pages; a page or comparison keeps the others.
   */
  function link(component: ComponentName) {
    return (intent: ActionIntent): string | undefined => {
      if (!cardRef || !state) return undefined;
      const input = intent.input as { card_ref?: CardRef; tab?: string; cursor?: string; other_version?: string; other_uid?: string };
      const detail = (ref: CardRef, extra: Parameters<typeof writeDetail>[1]) => `${base}/cards/detail${writeDetail(ref, extra)}`;
      switch (intent.name) {
        case 'card.version':
          return input.card_ref && detail({ ...input.card_ref, uid: undefined }, { tab: data.tab });
        case 'card.open':
          return input.card_ref && detail(input.card_ref, {});
        case 'card.tab':
          return detail(cardRef, { ...state, tab: input.tab, chooser: undefined });
        case 'card.versions':
          return component === 'CardHeader'
            ? detail(cardRef, { ...state, tab: data.tab, chooser: { cursor: input.cursor } })
            : detail(cardRef, { ...state, tab: 'versions', chooser: undefined, versions: input.cursor });
        case 'related.more':
          return detail(cardRef, { ...state, tab: data.tab, chooser: undefined, ...(component === 'RelationshipList' ? { inbound: input.cursor } : { related: input.cursor }) });
        case 'prompt.compare':
          return detail(cardRef, { ...state, tab: 'versions', chooser: undefined, compare: input.other_version, compareUid: input.other_uid });
      }
      return undefined;
    };
  }

  /** A component's intents: each navigation goes to its link; Open in Observe to this Card's workload records. */
  function onaction(component: ComponentName) {
    return (intent: ActionIntent) => {
      const valid = validateIntent(component, intent);
      if ('code' in valid) return setActions((shown) => ({ ...shown, [intent.name]: { state: 'error', problem: valid } }));
      const href = valid.name === 'card.open_in_observe' ? uid && `${base}/observe?${new URLSearchParams({ where: JSON.stringify([{ column: 'workload_card_uid', value: uid }]) })}` : link(component)(valid);
      if (!href) return;
      setActions((shown) => ({ ...shown, [valid.name]: { state: 'pending' } }));
      void Promise.resolve(navigate(href, { preventScrollReset: valid.name !== 'card.open' })).finally(() => setActions(({ [valid.name]: _done, ...rest }) => rest));
    };
  }

  /** The header's primary action, as the link it is: a Prompt's first Agent, a Verifier's results, a Model's records. */
  const primary = agent ? (
    <Link className={PRIMARY} to={`${base}/cards/detail${writeDetail(agent)}`}>
      Open {agent.name}
    </Link>
  ) : data.verifier && uid ? (
    <Link className={PRIMARY} to={`${base}/verify?${new URLSearchParams({ where: JSON.stringify([{ column: 'verifier_card_uid', value: uid }]) })}`}>
      Results in Verify
    </Link>
  ) : data.ranges && uid ? (
    <Link className={PRIMARY} to={`${base}/observe?${new URLSearchParams({ from: data.ranges.observe.from, to: data.ranges.observe.to, where: JSON.stringify([{ column: 'subject_card_uid', value: uid }]) })}`}>
      Open in Observe ↗
    </Link>
  ) : undefined;

  const prompts = data.prompts?.result;
  /** The Experiment workspace's page; a single Run or a comparison is its own page, without the Card's header. */
  const expState = data.experiment ? readExperimentState(new URLSearchParams(here.search)) : undefined;
  const runPage = !!expState && experimentPage(expState) !== 'table';
  let body = null;
  if (data.problem) body = <ProblemNotice problem={data.problem} />;
  else if (switching) body = <EmptyState title={`Loading ${next?.get('name')}@${next?.get('version')}`} />;
  else if (data.charts) body = <ServiceCharts base={base} back={`${here.pathname}${here.search}`} {...data.charts} />;
  else if (data.files) body = <CardFiles {...data.files} href={uid ? (path) => `${base}/cards/artifact?${new URLSearchParams({ uid, path })}` : undefined} />;
  else if (data.yaml) body = <CardFacts {...data.yaml} />;
  else if (data.diff) body = 'code' in data.diff ? <ProblemNotice problem={data.diff} /> : <VersionDiff {...data.diff} actions={actions} onaction={onaction('VersionDiff')} link={link('VersionDiff')} />;
  else if (data.versions && cardRef) body = <VersionList base={base} current={cardRef} cursor={state?.versions} versions={data.versions} />;
  else if (data.experiment && cardRef && uid && expState) {
    const search = new URLSearchParams(here.search);
    const expHref = (patch: Parameters<typeof nextExperimentState>[1]) => `${here.pathname}${writeExperimentState(nextExperimentState(expState, patch), search)}`;
    body = (
      <ExperimentWorkspace
        experiment={{ kind: 'Experiment', name: cardRef.name, version: cardRef.version, uid }}
        // The shell's viewer is the newest any read named, the workspace's own included: a Run or listing read as one viewer is never shown, or reported to Recent, as another.
        viewer={shell?.viewer ?? data.viewer}
        state={expState}
        executor={expExecutor}
        href={expHref}
        go={(patch) => {
          const next = nextExperimentState(expState, patch);
          // Opening another Run or page starts at its top; a filter, tab or page of the same view keeps the reader's place.
          void navigate(expHref(patch), { preventScrollReset: experimentPage(next) === experimentPage(expState) && next.run === expState.run });
        }}
        onRunOpened={shell?.runOpened}
        artifactHref={(artifactUid, path, inline) => `${base}/cards/artifact?${new URLSearchParams({ uid: artifactUid, path, ...(inline ? { inline: '1' } : {}) })}`}
      />
    );
  } else if (data.facts && data.relationships && cardRef)
    body = (
      <div className="grid items-start gap-4 lg:grid-cols-[minmax(0,1fr)_380px]">
        <div className={COLUMN}>
          {data.verifier ? (
            <VerifierDefinition key={`${cardRef.name}@${cardRef.version}`} {...data.verifier.definition} />
          ) : data.service && card ? (
            <ServiceOverview base={base} spec={card.spec as CardTypes.ServiceSpec} selection={data.service.selection} bindings={data.service.bindings} range={data.service.range} />
          ) : data.artifacts && card ? (
            <SubjectOverview base={base} card={card} artifacts={data.artifacts} verification={data.ranges?.verify} />
          ) : data.prompt ? (
            <>
              <PromptMessages {...data.prompt.messages} />
              <PromptVariables {...data.prompt.variables} />
              <UsedBy {...data.prompt.usedBy} actions={actions} onaction={onaction('UsedBy')} link={link('UsedBy')} />
            </>
          ) : (
            <>
              {prompts?.state === 'populated' ? (
                <>
                  {prompts.data.prompts.map((prompt) => (
                    <section key={`${prompt.input.cardRef.name}@${prompt.input.cardRef.version}`} className="flex flex-col gap-2" aria-label={`Prompt ${prompt.input.cardRef.name}@${prompt.input.cardRef.version}`}>
                      <Link className={cn(LINK, MONO)} to={`${base}/cards/detail${writeDetail(prompt.input.cardRef)}`}>
                        {prompt.input.cardRef.name}@{prompt.input.cardRef.version}
                      </Link>
                      <PromptMessages {...prompt} />
                    </section>
                  ))}
                  {prompts.data.next && (
                    <Link className={cn(CONTROL, 'self-start')} to={`${base}/cards/detail${writeDetail(cardRef, { ...state, chooser: undefined, related: prompts.data.next })}`} preventScrollReset>
                      Next page of Prompts
                    </Link>
                  )}
                </>
              ) : (
                prompts && unsettled(prompts, 'Loading Prompts')
              )}
              <CardFacts {...data.facts} />
            </>
          )}
        </div>
        <aside className={COLUMN}>
          {data.verifier && <RunsOn {...data.verifier.runsOn} actions={actions} onaction={onaction('RunsOn')} link={link('RunsOn')} />}
          {data.service && card && <ServiceDeclared spec={card.spec as CardTypes.ServiceSpec} selection={data.service.selection} />}
          <RelationshipList {...data.relationships} actions={actions} onaction={onaction('RelationshipList')} link={link('RelationshipList')} label={relationshipLabel} />
          {(data.prompt || data.verifier || data.service || data.artifacts) && <CardFacts {...data.facts} extra={declaredFacts()} only={metadataRows} />}
        </aside>
      </div>
    );

  return (
    <>
      <Crumbs
        items={[
          { label: data.tenantKey },
          { label: 'Cards', href: `${base}/cards` },
          ...(cardRef ? [{ label: cardRef.kind }, runPage && expState ? { label: `${cardRef.name}@${cardRef.version}`, href: `${here.pathname}${writeExperimentState(nextExperimentState(expState, { run: undefined, cmp: [] }), new URLSearchParams(here.search))}` } : { label: cardRef.name }] : []),
          ...(runPage && expState ? [{ label: expState.run ? 'Run' : 'Compare' }] : []),
        ]}
      />
      {runPage && !data.problem && !switching ? null : header && !data.problem && !switching ? (
        <CardHeader {...header} actions={actions} onaction={onaction('CardHeader')} link={link('CardHeader')} primary={primary} />
      ) : (
        <h1 className="sr-only">{cardRef ? `${cardRef.name} (${cardRef.kind})` : 'Card'}</h1>
      )}
      {body && <div className={BODY}>{body}</div>}
    </>
  );
}
