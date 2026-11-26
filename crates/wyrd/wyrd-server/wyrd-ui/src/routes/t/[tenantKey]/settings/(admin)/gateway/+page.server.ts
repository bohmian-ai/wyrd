import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { budgetsOf, captureOf, draftOf, fallbackOf, limitsOf, loadOverview, loadUnpricedMonth, modelRef, rangeOf, type Draft, type Section } from '$lib/gateway';
import { act, call, read } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

/** The four tabs, in the URL as `?tab=`; Overview has no parameter. */
const TABS = ['overview', 'deployments', 'controls', 'pricing'] as const;
type Tab = (typeof TABS)[number];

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

/**
 * The names Controls' selects offer: the first page of choices, and in one
 * more batch any principal a stored limit or budget names beyond it, so a
 * stored subject keeps its label.
 */
async function principals(session: BrowserSession, controls: Promise<{ value: CardTypes.GatewayControlsView | null }>) {
  const [page, { value }] = await Promise.all([read<CardTypes.PrincipalChoicePage>(session, '/principals/choices'), controls]);
  const listed = new Set(page.choices.map((choice) => choice.principal_id));
  const missing = [...new Set(value ? subjects(value) : [])].filter((id) => !listed.has(id)).slice(0, 200);
  const named = missing.length ? (await read<CardTypes.PrincipalChoicePage>(session, `/principals/choices?ids=${missing.join(',')}`)).choices : [];
  return [...page.choices, ...named].map((choice) => ({ id: choice.principal_id, label: choice.label }));
}

/**
 * One tab's reads as this session, issued together. Each tab reads one
 * bounded administration view; Overview adds its one grouped
 * `bifrost.gateway.calls` read, and Controls the names its selects offer and
 * one count of this month's unpriced calls, taking Role names from the
 * Settings layout.
 */
export const load: PageServerLoad = async ({ locals, url, request, parent }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const param = url.searchParams.get('tab');
  const tab: Tab = TABS.includes(param as Tab) ? (param as Tab) : 'overview';
  const executor = () => nodeExecutor(session.client());
  const now = Date.now();

  if (tab === 'overview') {
    const range = rangeOf(url.searchParams.get('range'));
    // The deployment filter is a bound parameter, so the calls are read alongside the view; a name no deployment has matches no call.
    const deployment = url.searchParams.get('deployment') || null;
    const [listed, { overview, problem }] = await Promise.all([view<CardTypes.GatewayOverviewView>(session, tab, url), loadOverview(executor(), range, now, deployment, request.signal)]);
    return {
      tab: 'overview' as const,
      now,
      deployments: listed.value?.deployments ?? null,
      problem: listed.problem,
      range,
      deployment,
      overview,
      overviewProblem: problem,
      recording: listed.value?.recording ?? null
    };
  }
  if (tab === 'deployments') return { tab: 'deployments' as const, now, view: await view<CardTypes.GatewayDeploymentsView>(session, tab, url, ['after']) };
  if (tab === 'controls') {
    const controls = view<CardTypes.GatewayControlsView>(session, tab, url);
    const [policy, names, unpricedMonth, { roleNames }] = await Promise.all([controls, owned(() => principals(session, controls)), loadUnpricedMonth(executor(), now, request.signal), parent()]);
    return {
      tab: 'controls' as const,
      now,
      deployments: policy.value?.deployments ?? [],
      draft: policy.value ? draftOf(policy.value, policy.value.fallback, policy.value.capture) : null,
      problem: policy.problem,
      currency: policy.value?.currency ?? 'USD',
      principals: names.value ?? [],
      roles: roleNames ?? [],
      quotas: policy.value?.quotas ?? null,
      unpricedMonth
    };
  }
  return { tab: 'pricing' as const, now, view: await view<CardTypes.GatewayPricingView>(session, tab, url, ['after', 'model', 'before']) };
};

/** The submitted draft section; a malformed form is a validation refusal. */
function submitted<K extends keyof Draft>(form: FormData, key: K): Draft[K] {
  const value = form.get(key);
  if (typeof value !== 'string' || value.length > 262_144) reject('validation');
  try {
    return JSON.parse(value) as Draft[K];
  } catch {
    reject('validation');
  }
}

/** Replace only the named governance sections; pricing and the others stay as stored. */
async function govern(session: BrowserSession, change: () => CardTypes.GatewayGovernancePatch) {
  let patch: CardTypes.GatewayGovernancePatch;
  try {
    patch = change();
  } catch {
    reject('validation');
  }
  await call(session, 'PATCH', GOVERNANCE, patch);
}

/** A confirmed save names its card and when the server accepted it. */
const saved = (section: Section) => ({ section, at: Date.now() });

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

export const actions: Actions = {
  /** Replace the limits; budgets, prices and unknown-cost admission are kept as stored. */
  limits: (event) =>
    act(event, async (form, session) => {
      await govern(session, () => ({ limits: limitsOf(submitted(form, 'limits')) }));
      return saved('limits');
    }),
  /** Replace the budgets and unknown-cost admission, in the workspace's pricing currency, which the server checks. */
  budgets: (event) =>
    act(event, async (form, session) => {
      const unknown = submitted(form, 'unknown');
      await govern(session, () => ({ budgets: budgetsOf(submitted(form, 'budgets'), field(form, 'currency')), unknown_cost: unknown.cost }));
      return saved('budgets');
    }),
  /** Replace the fallback rules, or remove the policy when no rule is left. */
  fallback: (event) =>
    act(event, async (form, session) => {
      const rules = submitted(form, 'fallback');
      let policy: CardTypes.GatewayFallbackPolicy;
      try {
        policy = fallbackOf(rules);
      } catch {
        reject('validation');
      }
      if (policy.rules.length) await call(session, 'PUT', FALLBACK, policy);
      else await call(session, 'DELETE', FALLBACK);
      return saved('fallback');
    }),
  /** Replace capture; it is controlled independently of governance. */
  capture: (event) =>
    act(event, async (form, session) => {
      await call(session, 'PUT', CAPTURE, captureOf(submitted(form, 'capture')));
      return saved('capture');
    }),
  /**
   * Add a negotiated price version for one model, from its start. Earlier
   * versions are kept, so calls admitted before it keep their price.
   */
  price: (event) =>
    act(event, async (form, session) => {
      const model = modelRef(field(form, 'model'));
      const from = field(form, 'from');
      if (!/^\d{4}-\d{2}-\d{2}$/.test(from) || Number.isNaN(Date.parse(from))) reject('validation');
      const rates = (
        [
          ['input', 'input_tokens'],
          ['output', 'output_tokens'],
          ['cached', 'cache_read_input_tokens']
        ] as const
      ).flatMap(([name, dimension]) => (optional(form, name) ? [{ dimension, unit: '1m_tokens', price: optional(form, name) }] : []));
      // The server names the version and refuses a currency or start that clashes with stored prices.
      await call(session, 'POST', PRICES, { model, currency: field(form, 'currency'), effective_at: `${from}T00:00:00Z`, rates });
      return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}` };
    }),
  /** Stop every negotiated price for one model; its versions stay so recorded calls keep their provenance. */
  unprice: (event) =>
    act(event, async (form, session) => {
      const model = modelRef(field(form, 'model'));
      await call(session, 'POST', `${PRICES}/retire`, { model });
      return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}` };
    })
};
