import { Link, redirect, useLoaderData, useLocation, useNavigate, type ActionFunctionArgs, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import {
  SECTIONS,
  budgetsOf,
  captureOf,
  draftOf,
  fallbackOf,
  frozenWindow,
  limitsOf,
  loadPanels,
  loadUnpricedMonth,
  modelRef,
  rangeOf,
  tabOf,
  type Draft,
  type Read,
  type Section,
  type Tab,
} from '$lib/gateway';
import { call, read, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import { BODY, CONTROL } from '~/components/repositories/parts';
import { Controls } from '~/components/settings/gateway/Controls';
import { Deployments } from '~/components/settings/gateway/Deployments';
import { Overview, modelsKey } from '~/components/settings/gateway/Overview';
import { Pricing } from '~/components/settings/gateway/Pricing';
import { PageHeader, Tabs } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { modelsPage } from '~/server/gateway';
import { requireTenantSession, tenantAction } from '~/server/session';

const GOVERNANCE = '/admin/gateway/governance-policy';
const FALLBACK = '/admin/gateway/fallback-policy';
const CAPTURE = '/admin/gateway/capture-policy';
const PRICES = '/admin/gateway/model-prices';

/** Read one `/v1` answer; a refusal or outage becomes its safe problem, never an empty success. */
async function owned<T>(value: () => Promise<T>): Promise<{ value: T; problem: null } | { value: null; problem: WyrdProblem }> {
  try {
    return { value: await value(), problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { value: null, problem: safeProblem(cause) };
  }
}

/** One tab's administration view, carrying the URL's paging and, on Pricing, the opened model's history page. */
function view<T>(session: BrowserSession, tab: Tab, url: URL, keys: readonly string[] = []) {
  const query = new URLSearchParams();
  for (const key of keys) {
    const value = url.searchParams.get(key);
    if (value) query.set(key, value);
  }
  const search = query.toString();
  return owned(() => read<T>(session, `/admin/gateway/views/${tab}${search ? `?${search}` : ''}`));
}

/** Principal ids the stored limits and budgets name. */
const subjects = (controls: CardTypes.GatewayControlsView) =>
  [...controls.limits, ...controls.budgets].flatMap(({ subject }) => (typeof subject !== 'string' && 'principal' in subject ? [subject.principal.principal_id] : []));

const choice = (c: CardTypes.PrincipalChoice) => ({ id: c.principal_id, label: c.label });

/**
 * The names Controls' selects offer: the first page of choices with its
 * cursor, and in one more batch any principal a stored limit or budget names
 * beyond it, so a stored subject keeps its label.
 */
async function principals(session: BrowserSession, controls: Promise<{ value: CardTypes.GatewayControlsView | null }>) {
  const [page, { value }] = await Promise.all([read<CardTypes.PrincipalChoicePage>(session, '/principals/choices'), controls]);
  const listed = new Set(page.choices.map((one) => one.principal_id));
  const missing = [...new Set(value ? subjects(value) : [])].filter((id) => !listed.has(id)).slice(0, 200);
  const named = missing.length ? (await read<CardTypes.PrincipalChoicePage>(session, `/principals/choices?ids=${missing.join(',')}`)).choices : [];
  return { choices: page.choices.map(choice), named: named.map(choice), next: page.next ?? null };
}

/** The selects that page past their first 200 entries, each read one page at a time from its owner's cursor. */
const LISTS = ['overview', 'controls', 'principals'] as const;
type List = (typeof LISTS)[number];

/** An Overview read that threw is its safe problem, so one panel's failure leaves the others. */
const panel = <T,>(reading: Promise<Read<T>>): Promise<Read<T>> => reading.catch((cause): Read<T> => ({ value: null, problem: safeProblem(cause) as Problem }));

/**
 * One tab's reads as this session, issued together. Each tab reads one
 * bounded administration view. Overview adds its four range panels and one
 * page of its model table, all over the one window the URL's `at` froze,
 * each streamed as its own settled promise once the view answers;
 * without one this resolves it from the clock and redirects to it with the
 * model cursor dropped, so a range, deployment or refresh link resolves a new
 * window for every panel and the table alike. Paging the table keeps `at`
 * and reruns none of this: `shouldRevalidate` holds this loader, and Overview
 * reads the page from the `gateway/models` route. Controls adds the names its
 * selects offer and one count of this month's unpriced calls, and reads Role
 * pages itself, through the Settings Role picker route.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const tab = tabOf(url.searchParams.get('tab'));
  const now = Date.now();
  // A tab change holds the Settings layout's read, so this names the principal it was read as.
  const shown = { tenant: { key: session.tenantKey, name: session.tenantName }, viewer: session.principalId, now };
  const executor = () => nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));

  if (tab === 'overview') {
    const range = rangeOf(url.searchParams.get('range'));
    const window = frozenWindow(range, url.searchParams.get('at'));
    if (!window) {
      const resolved = new URL(url);
      resolved.searchParams.set('at', String(now));
      resolved.searchParams.delete('after');
      resolved.searchParams.delete('before');
      throw redirect(`${resolved.pathname}${resolved.search}`, 303);
    }
    // The deployment filter is a bound parameter; a name no deployment has matches no call.
    const deployment = url.searchParams.get('deployment') || null;
    // Every read starts now, over the one window and deployment; only the administration view gates the page.
    // Each is settled as it starts, so one cancelled while the view is read never rejects unobserved.
    const gated = new AbortController();
    const signal = AbortSignal.any([request.signal, gated.signal]);
    const panels = loadPanels(executor(), range, window, deployment, signal);
    const reads = { tiles: panel(panels.tiles), costs: panel(panels.costs), outcomes: panel(panels.outcomes), latency: panel(panels.latency) };
    const models = modelsPage(session, window, url, signal).then((page) => page.models);
    const overview = await settle(read<CardTypes.GatewayOverviewView>(session, '/admin/gateway/views/overview')).catch((cause: unknown) => {
      gated.abort();
      throw cause;
    });
    // A refused view shows none of them, so the reads it gates stop.
    if ('problem' in overview) gated.abort();
    // Each panel and the model page stream as their own settled promise, so a slow or refused one holds no sibling.
    return { ...shown, tab: 'overview' as const, range, deployment, view: overview, modelsKey: modelsKey(url.searchParams), models, ...reads };
  }
  if (tab === 'deployments') return { ...shown, tab: 'deployments' as const, view: await view<CardTypes.GatewayDeploymentsView>(session, tab, url, ['after']) };
  if (tab === 'controls') {
    const controls = view<CardTypes.GatewayControlsView>(session, tab, url);
    const [policy, names, unpricedMonth] = await Promise.all([controls, owned(() => principals(session, controls)), loadUnpricedMonth(executor(), now, request.signal)]);
    return {
      ...shown,
      tab: 'controls' as const,
      deployments: policy.value?.deployments ?? [],
      next: policy.value?.next ?? null,
      draft: policy.value ? draftOf(policy.value, policy.value.fallback, policy.value.capture) : null,
      problem: policy.problem,
      currency: policy.value?.currency ?? 'USD',
      principals: names.value ? [...names.value.choices, ...names.value.named] : [],
      principalsNext: names.value?.next ?? null,
      quotas: policy.value?.quotas ?? null,
      unpricedMonth,
    };
  }
  return { ...shown, tab: 'pricing' as const, view: await view<CardTypes.GatewayPricingView>(session, tab, url, ['after', 'model', 'before']) };
}

/** What this page's loader answers, one shape per tab. */
export type GatewayData = ReturnType<typeof useLoaderData<typeof loader>>;

/**
 * What a Gateway form answers: a refusal that changed nothing, a card's
 * sections as the server stored them, a price save's re-read Pricing view, or
 * one more page of a select's choices.
 */
export type GatewayActed = {
  problem?: WyrdProblem;
  section?: string;
  at?: number;
  stored?: Partial<Draft>;
  quotas?: CardTypes.GatewayControlsView['quotas'] | null;
  model?: string;
  view?: CardTypes.GatewayPricingView;
  more?: { list: List; items: unknown[]; next: string | null };
};

const exceptModelPage = exceptParams('after', 'before');
/**
 * Every save answers what it stored and every More its page, each applied in place: no form reloads this page.
 * On Overview a navigation that changes only the model cursor reloads nothing either: the table reads its own page.
 * The other tabs page their administration view by `after`, so they keep the default.
 */
export const shouldRevalidate = (args: ShouldRevalidateFunctionArgs) =>
  !args.formMethod && (tabOf(args.nextUrl.searchParams.get('tab')) === 'overview' ? exceptModelPage(args) : args.defaultShouldRevalidate);

/** The submitted draft section; a malformed form is a validation refusal. */
function submitted<K extends keyof Draft>(form: FormData, key: K): Draft[K] {
  const value = form.get(key);
  if (typeof value !== 'string' || value.length > 262_144) reject('validation');
  try {
    return JSON.parse(value) as Draft[K];
  } catch {
    return reject('validation');
  }
}

/** `build`'s wire form of a submitted draft; a draft it cannot express is a validation refusal. */
function wire<T>(build: () => T): T {
  try {
    return build();
  } catch {
    return reject('validation');
  }
}

/** Replace only the named governance sections; pricing and the others stay as stored. Answers the stored governance. */
async function govern(session: BrowserSession, change: () => CardTypes.GatewayGovernancePatch) {
  return (await (await call(session, 'PATCH', GOVERNANCE, wire(change))).json()) as CardTypes.GatewayGovernancePolicy;
}

type Stored = { governance?: CardTypes.GatewayGovernancePolicy; fallback?: CardTypes.GatewayFallbackPolicy; capture?: CardTypes.GatewayCapturePolicy };
/**
 * A confirmed save: its card, when the server accepted it, and that card's sections as the server stored them,
 * which the card takes back in place, so a save never reloads the page.
 */
function saved(section: Section, stored: Stored): GatewayActed {
  const draft = draftOf(stored.governance ?? { limits: [], budgets: [], unknown_cost: 'allow_unpriced' }, stored.fallback ?? { rules: [] }, stored.capture ?? { mode: 'disabled', payload_fields: [], version: 0 });
  return { section, at: Date.now(), stored: Object.fromEntries(SECTIONS[section].map((key) => [key, draft[key]])) as Partial<Draft> };
}

/** One required, bounded text field. */
function field(form: FormData, name: string): string {
  const value = form.get(name);
  if (typeof value !== 'string' || !value.trim() || value.length > 256) reject('validation');
  return value.trim();
}
const optional = (form: FormData, name: string) => {
  const value = form.get(name);
  return typeof value === 'string' ? value.trim() : '';
};

/** A price save's answer: the Pricing view the page shows, re-read once for the saved model, in place of a page reload. */
async function priced(session: BrowserSession, form: FormData, model: CardTypes.ModelRef): Promise<GatewayActed> {
  const query = new URLSearchParams({ model: `${model.deployment}/${model.model}` });
  const after = optional(form, 'after');
  if (after) query.set('after', after);
  const pricing = await read<CardTypes.GatewayPricingView>(session, `/admin/gateway/views/pricing?${query}`);
  return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}`, view: pricing };
}

/** Every Gateway mutation and page read, by the `intent` its form posts. */
const INTENTS: Readonly<Record<string, (form: FormData, session: BrowserSession) => Promise<GatewayActed>>> = {
  /** Replace the limits; budgets, prices and unknown-cost admission are kept as stored. */
  async limits(form, session) {
    return saved('limits', { governance: await govern(session, () => ({ limits: limitsOf(submitted(form, 'limits')) })) });
  },
  /**
   * Replace the budgets and unknown-cost admission, in the workspace's pricing currency, which the server checks.
   * Answers enforcement's quotas for the saved budgets too, read once from the Controls view, so no fact of the
   * replaced configuration is shown as current.
   */
  async budgets(form, session) {
    const unknown = submitted(form, 'unknown');
    const stored = saved('budgets', { governance: await govern(session, () => ({ budgets: budgetsOf(submitted(form, 'budgets'), field(form, 'currency')), unknown_cost: unknown.cost })) });
    const { value } = await owned(() => read<CardTypes.GatewayControlsView>(session, '/admin/gateway/views/controls?limit=1'));
    return { ...stored, quotas: value?.quotas ?? null };
  },
  /** One more page of a select's choices, after the last one it shows, from that list's owner. */
  async more(form, session) {
    const list = field(form, 'list') as List;
    if (!LISTS.includes(list)) reject('validation');
    const after = encodeURIComponent(field(form, 'after'));
    if (list === 'principals') {
      const page = await read<CardTypes.PrincipalChoicePage>(session, `/principals/choices?after=${after}`);
      return { more: { list, items: page.choices.map(choice), next: page.next ?? null } };
    }
    const page = await read<CardTypes.GatewayOverviewView | CardTypes.GatewayControlsView>(session, `/admin/gateway/views/${list}?after=${after}`);
    return { more: { list, items: [...page.deployments], next: page.next ?? null } };
  },
  /** Replace the fallback rules, or remove the policy when no rule is left. */
  async fallback(form, session) {
    const rules = submitted(form, 'fallback');
    const policy = wire(() => fallbackOf(rules));
    if (!policy.rules.length) {
      await call(session, 'DELETE', FALLBACK);
      return saved('fallback', {});
    }
    return saved('fallback', { fallback: (await (await call(session, 'PUT', FALLBACK, policy)).json()) as CardTypes.GatewayFallbackPolicy });
  },
  /** Replace capture; it is controlled independently of governance. */
  async capture(form, session) {
    return saved('capture', { capture: (await (await call(session, 'PUT', CAPTURE, captureOf(submitted(form, 'capture')))).json()) as CardTypes.GatewayCapturePolicy });
  },
  /**
   * Add a negotiated price version for one model, from its start. Earlier
   * versions are kept, so calls admitted before it keep their price.
   */
  async price(form, session) {
    const model = wire(() => modelRef(field(form, 'model')));
    const from = field(form, 'from');
    if (!/^\d{4}-\d{2}-\d{2}$/.test(from) || Number.isNaN(Date.parse(from))) reject('validation');
    const rates = (
      [
        ['input', 'input_tokens'],
        ['output', 'output_tokens'],
        ['cached', 'cache_read_input_tokens'],
      ] as const
    ).flatMap(([name, dimension]) => (optional(form, name) ? [{ dimension, unit: '1m_tokens', price: optional(form, name) }] : []));
    // The server names the version and refuses a currency or start that clashes with stored prices.
    await call(session, 'POST', PRICES, { model, currency: field(form, 'currency'), effective_at: `${from}T00:00:00Z`, rates });
    return priced(session, form, model);
  },
  /** Stop every negotiated price for one model; its versions stay so recorded calls keep their provenance. */
  async unprice(form, session) {
    const model = wire(() => modelRef(field(form, 'model')));
    await call(session, 'POST', `${PRICES}/retire`, { model });
    return priced(session, form, model);
  },
};

/** Run the Gateway form the `intent` names, as the tenant's session and from this origin only. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, (form, session) => {
    const intent = form.get('intent');
    if (typeof intent !== 'string' || !Object.hasOwn(INTENTS, intent)) reject('validation');
    return INTENTS[intent](form, session);
  });
}

const TABS = [
  { id: 'overview', label: 'Overview' },
  { id: 'deployments', label: 'Deployments' },
  { id: 'controls', label: 'Controls' },
  { id: 'pricing', label: 'Pricing' },
] as const;

/**
 * Settings → LLM Gateway: one page, four tabs in the URL (`?tab=`). Keys are
 * not managed here: a deployment names its credential, and Secrets creates,
 * replaces, revokes and renews it.
 */
export default function TenantSettingsGateway() {
  const data = useLoaderData<typeof loader>();
  const location = useLocation();
  const navigate = useNavigate();
  const tenant =`/t/${encodeURIComponent(data.tenant.key)}`;
  /** This page's URL with `change` applied; a null value removes that parameter. */
  const here = (change: Record<string, string | null>) => {
    const query = new URLSearchParams(location.search);
    for (const [key, value] of Object.entries(change)) {
      if (value === null) query.delete(key);
      else query.set(key, value);
    }
    return `${location.pathname}${query.size ? `?${query}` : ''}`;
  };
  /** Another Settings section or Gateway tab, with `params`; a path starting with `/` is from the tenant root. */
  const to = (path: string, params: Record<string, string> = {}) => {
    const search = new URLSearchParams(params).toString();
    return `${tenant}${path.startsWith('/') ? path : `/settings/${path}`}${search ? `?${search}` : ''}`;
  };

  return (
    <>
      <title>{`LLM Gateway · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        className="border-b-0 pb-3"
        title="LLM Gateway"
        description={`Model calls ${data.tenant.name} routes through Wyrd: traffic, cost, controls and prices.`}
        actions={
          <Link className={CONTROL} to={to('secrets')}>
            Provider keys in Secrets
          </Link>
        }
      />
      <Tabs className="px-6" aria-label="LLM Gateway" tabs={TABS} value={data.tab} onChange={(tab) => void navigate(to('gateway', tab === 'overview' ? {} : { tab }))} />
      <div className={BODY}>
        {data.tab === 'overview' ? (
          <Overview key={data.tenant.key} data={data} here={here} to={to} />
        ) : data.tab === 'deployments' ? (
          <Deployments data={data} here={here} to={to} />
        ) : data.tab === 'controls' ? (
          <Controls data={data} to={to} />
        ) : (
          <Pricing data={data} here={here} to={to} />
        )}
      </div>
    </>
  );
}
