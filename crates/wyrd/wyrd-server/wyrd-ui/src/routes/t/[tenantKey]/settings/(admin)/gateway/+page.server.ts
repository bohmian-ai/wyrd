import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { SECTIONS, budgetsOf, captureOf, draftOf, fallbackOf, limitsOf, frozenWindow, loadModels, loadUnpricedMonth, modelCursor, modelRef, rangeOf, tabOf, type Draft, type Section, type Tab } from '$lib/gateway';
import { readCursor } from '$lib/repositories-host';
import { act, call, read } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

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
  const listed = new Set(page.choices.map((choice) => choice.principal_id));
  const missing = [...new Set(value ? subjects(value) : [])].filter((id) => !listed.has(id)).slice(0, 200);
  const named = missing.length ? (await read<CardTypes.PrincipalChoicePage>(session, `/principals/choices?ids=${missing.join(',')}`)).choices : [];
  return { choices: page.choices.map(choice), named: named.map(choice), next: page.next ?? null };
}

/** The selects that page past their first 200 entries, each read one page at a time from its owner's cursor. */
const LISTS = ['overview', 'controls', 'principals'] as const;
type List = (typeof LISTS)[number];

/**
 * One tab's reads as this session, issued together. Each tab reads one
 * bounded administration view; the Gateway layout owns Overview's view and
 * range panels, so Overview here reads one page of its model table over the
 * layout's window from the URL, which alone reruns when that table pages. Controls adds the names its selects
 * offer and one count of this month's unpriced calls, and reads Role pages
 * itself, through the Settings Role picker route.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const tab = tabOf(url.searchParams.get('tab'));
  const executor = () => nodeExecutor(session.client(), (path) => session.api('GET', path));

  if (tab === 'overview') {
    // The window is the layout's, frozen in the URL; without one the layout redirects to it, so nothing is read here.
    const window = frozenWindow(rangeOf(url.searchParams.get('range')), url.searchParams.get('at'));
    if (!window) return { tab: 'overview' as const, models: null };
    const deployment = url.searchParams.get('deployment') || null;
    const after = modelCursor(readCursor(url.searchParams, 'after'));
    const before = after ? null : modelCursor(readCursor(url.searchParams, 'before'));
    const cursor = after ? { after } : before ? { before } : null;
    const models = loadModels(executor(), window, deployment, cursor, request.signal);
    // A form post's page renders settled, keeping the action's status; see `settled`.
    return { tab: 'overview' as const, models: request.method === 'GET' ? models : await models };
  }
  const now = Date.now();
  if (tab === 'deployments') return { tab: 'deployments' as const, now, view: await view<CardTypes.GatewayDeploymentsView>(session, tab, url, ['after']) };
  if (tab === 'controls') {
    const controls = view<CardTypes.GatewayControlsView>(session, tab, url);
    const [policy, names, unpricedMonth] = await Promise.all([controls, owned(() => principals(session, controls)), loadUnpricedMonth(executor(), now, request.signal)]);
    return {
      tab: 'controls' as const,
      now,
      deployments: policy.value?.deployments ?? [],
      next: policy.value?.next ?? null,
      draft: policy.value ? draftOf(policy.value, policy.value.fallback, policy.value.capture) : null,
      problem: policy.problem,
      currency: policy.value?.currency ?? 'USD',
      principals: names.value ? [...names.value.choices, ...names.value.named] : [],
      principalsNext: names.value?.next ?? null,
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

/** Replace only the named governance sections; pricing and the others stay as stored. Answers the stored governance. */
async function govern(session: BrowserSession, change: () => CardTypes.GatewayGovernancePatch) {
  let patch: CardTypes.GatewayGovernancePatch;
  try {
    patch = change();
  } catch {
    reject('validation');
  }
  return (await (await call(session, 'PATCH', GOVERNANCE, patch)).json()) as CardTypes.GatewayGovernancePolicy;
}

type Stored = { governance?: CardTypes.GatewayGovernancePolicy; fallback?: CardTypes.GatewayFallbackPolicy; capture?: CardTypes.GatewayCapturePolicy };
/**
 * A confirmed save: its card, when the server accepted it, and that card's sections as the server stored them,
 * which the card takes back in place, so a save never reloads the page.
 */
function saved(section: Section, stored: Stored) {
  const draft = draftOf(stored.governance ?? { limits: [], budgets: [], unknown_cost: 'allow_unpriced' }, stored.fallback ?? { rules: [] }, stored.capture ?? { mode: 'disabled', payload_fields: [], version: 0 });
  return { section, at: Date.now(), stored: Object.fromEntries(SECTIONS[section].map((key) => [key, draft[key]])) as Partial<Draft> };
}

/** A price save's answer: the Pricing view the page shows, re-read once for the saved model, in place of a page reload. */
async function priced(session: BrowserSession, form: FormData, model: CardTypes.ModelRef) {
  const query = new URLSearchParams({ model: `${model.deployment}/${model.model}` });
  const after = optional(form, 'after');
  if (after) query.set('after', after);
  const view = await read<CardTypes.GatewayPricingView>(session, `/admin/gateway/views/pricing?${query}`);
  return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}`, view };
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

export const actions: Actions = {
  /** Replace the limits; budgets, prices and unknown-cost admission are kept as stored. */
  limits: (event) =>
    act(event, async (form, session) => {
      return saved('limits', { governance: await govern(session, () => ({ limits: limitsOf(submitted(form, 'limits')) })) });
    }),
  /**
   * Replace the budgets and unknown-cost admission, in the workspace's pricing currency, which the server checks.
   * Answers enforcement's quotas for the saved budgets too, read once from the Controls view, so no fact of the
   * replaced configuration is shown as current.
   */
  budgets: (event) =>
    act(event, async (form, session) => {
      const unknown = submitted(form, 'unknown');
      const stored = saved('budgets', { governance: await govern(session, () => ({ budgets: budgetsOf(submitted(form, 'budgets'), field(form, 'currency')), unknown_cost: unknown.cost })) });
      const { value } = await owned(() => read<CardTypes.GatewayControlsView>(session, '/admin/gateway/views/controls?limit=1'));
      return { ...stored, quotas: value?.quotas ?? null };
    }),
  /** One more page of a select's choices, after the last one it shows, from that list's owner. */
  more: (event) =>
    act(event, async (form, session) => {
      const list = field(form, 'list') as List;
      if (!LISTS.includes(list)) reject('validation');
      const after = encodeURIComponent(field(form, 'after'));
      if (list === 'principals') {
        const page = await read<CardTypes.PrincipalChoicePage>(session, `/principals/choices?after=${after}`);
        return { more: { list, items: page.choices.map(choice), next: page.next ?? null } };
      }
      if (list === 'overview') {
        const page = await read<CardTypes.GatewayOverviewView>(session, `/admin/gateway/views/overview?after=${after}`);
        return { more: { list, items: page.deployments, next: page.next ?? null } };
      }
      const page = await read<CardTypes.GatewayControlsView>(session, `/admin/gateway/views/controls?after=${after}`);
      return { more: { list, items: page.deployments, next: page.next ?? null } };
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
      if (!policy.rules.length) {
        await call(session, 'DELETE', FALLBACK);
        return saved('fallback', {});
      }
      return saved('fallback', { fallback: (await (await call(session, 'PUT', FALLBACK, policy)).json()) as CardTypes.GatewayFallbackPolicy });
    }),
  /** Replace capture; it is controlled independently of governance. */
  capture: (event) =>
    act(event, async (form, session) => {
      return saved('capture', { capture: (await (await call(session, 'PUT', CAPTURE, captureOf(submitted(form, 'capture')))).json()) as CardTypes.GatewayCapturePolicy });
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
      return priced(session, form, model);
    }),
  /** Stop every negotiated price for one model; its versions stay so recorded calls keep their provenance. */
  unprice: (event) =>
    act(event, async (form, session) => {
      const model = modelRef(field(form, 'model'));
      await call(session, 'POST', `${PRICES}/retire`, { model });
      return priced(session, form, model);
    })
};
