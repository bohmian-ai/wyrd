import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import {
  captureOf,
  currencyOf,
  draftOf,
  fallbackOf,
  loadOverview,
  loadUnpricedMonth,
  modelRef,
  rangeOf,
  withBudgets,
  withLimits,
  type Draft,
  type Section
} from '$lib/gateway';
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

/** Read one `/v1` answer; a refusal or outage becomes its safe problem, never an empty success. */
async function owned<T>(value: () => Promise<T>): Promise<{ value: T; problem: null } | { value: null; problem: WyrdProblem }> {
  try {
    return { value: await value(), problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { value: null, problem: safeProblem(cause) };
  }
}

/** Names a principal is shown by, from the directory's first page of each kind. */
async function principals(session: BrowserSession) {
  const page = await read<CardTypes.PrincipalPage>(session, '/principals?limit=200');
  return page.principals.map((p) => ({ id: p.principal_id, label: p.display_name ?? p.name ?? p.email ?? p.principal_id }));
}

/**
 * One tab's reads as this session, issued together. Every tab lists the
 * deployments; Overview adds the two grouped `bifrost.gateway.calls` reads
 * and this server's recording health from status,
 * Deployments the credentials, fallback rules and replica-local cooldown,
 * Controls the three policies, the names its selects offer, enforcement's
 * quota view and one count of this month's unpriced calls, and Pricing the
 * status and governance prices.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const param = url.searchParams.get('tab');
  const tab: Tab = TABS.includes(param as Tab) ? (param as Tab) : 'overview';
  const deployments = owned(() => read<CardTypes.ProviderDeployment[]>(session, '/admin/gateway/provider-deployments'));
  const status = () => owned(() => read<CardTypes.GatewayStatusView>(session, '/admin/gateway/status'));
  const governance = () => owned(() => read<CardTypes.GatewayGovernancePolicy>(session, GOVERNANCE));
  const fallback = () => owned(() => read<CardTypes.GatewayFallbackPolicy>(session, FALLBACK));
  const executor = () => nodeExecutor(session.client());
  const now = Date.now();

  if (tab === 'overview') {
    const range = rangeOf(url.searchParams.get('range'));
    // The deployment filter is a bound parameter, so the calls are read alongside the list; a name no deployment has matches no call.
    const deployment = url.searchParams.get('deployment') || null;
    const [listed, { overview, problem }, health] = await Promise.all([deployments, loadOverview(executor(), range, now, deployment, request.signal), status()]);
    return { tab: 'overview' as const, now, deployments: listed, range, deployment, overview, overviewProblem: problem, recording: health.value?.recording ?? null, recordingProblem: health.problem };
  }
  if (tab === 'deployments') {
    const [listed, credentials, rules, health] = await Promise.all([
      deployments,
      owned(() => read<CardTypes.ProviderCredentialView[]>(session, '/admin/gateway/provider-credentials')),
      fallback(),
      status()
    ]);
    return { tab: 'deployments' as const, now, deployments: listed, credentials, fallback: rules, status: health };
  }
  if (tab === 'controls') {
    const [listed, policy, rules, capture, names, roles, health, unpricedMonth] = await Promise.all([
      deployments,
      governance(),
      fallback(),
      owned(() => read<CardTypes.GatewayCapturePolicy>(session, CAPTURE)),
      owned(() => principals(session)),
      owned(() => read<{ roles: CardTypes.RoleView[] }>(session, '/access/roles').then(({ roles }) => roles.map((role) => role.name))),
      status(),
      loadUnpricedMonth(executor(), now, request.signal)
    ]);
    const draft = policy.value && rules.value && capture.value ? draftOf(policy.value, rules.value, capture.value) : null;
    const problem = policy.problem ?? rules.problem ?? capture.problem;
    return {
      tab: 'controls' as const,
      now,
      deployments: listed,
      draft,
      problem,
      currency: policy.value ? currencyOf(policy.value) : 'USD',
      principals: names.value ?? [],
      roles: roles.value ?? [],
      quotas: health.value?.quotas ?? null,
      unpricedMonth
    };
  }
  const [listed, health, policy] = await Promise.all([deployments, status(), governance()]);
  return { tab: 'pricing' as const, now, deployments: listed, status: health, governance: policy };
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

/** Replace governance after reading it, so a card's Save changes only its own section. */
async function govern(session: BrowserSession, change: (current: CardTypes.GatewayGovernancePolicy) => CardTypes.GatewayGovernancePolicy) {
  const current = await read<CardTypes.GatewayGovernancePolicy>(session, GOVERNANCE);
  let next: CardTypes.GatewayGovernancePolicy;
  try {
    next = change(current);
  } catch {
    reject('validation');
  }
  await call(session, 'PUT', GOVERNANCE, { ...next, catalog_revision: undefined });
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
      await govern(session, (current) => withLimits(current, submitted(form, 'limits')));
      return saved('limits');
    }),
  /** Replace the budgets and unknown-cost admission, in the workspace's pricing currency. */
  budgets: (event) =>
    act(event, async (form, session) => {
      const unknown = submitted(form, 'unknown');
      await govern(session, (current) => withBudgets(current, submitted(form, 'budgets'), unknown.cost, currencyOf(current)));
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
      await govern(session, (current) => {
        const taken = new Set(current.pricing.filter((entry) => entry.model.deployment === model.deployment && entry.model.model === model.model).map((entry) => entry.version));
        let version = `tenant-${from}`;
        for (let n = 2; taken.has(version); n++) version = `tenant-${from}-${n}`;
        return {
          ...current,
          pricing: [...current.pricing, { model, version, currency: field(form, 'currency'), effective_at: `${from}T00:00:00Z`, active: true, rates }]
        };
      });
      return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}` };
    }),
  /** Stop every negotiated price for one model; its versions stay so recorded calls keep their provenance. */
  unprice: (event) =>
    act(event, async (form, session) => {
      const model = modelRef(field(form, 'model'));
      await govern(session, (current) => ({
        ...current,
        pricing: current.pricing.map((entry) => (entry.model.deployment === model.deployment && entry.model.model === model.model ? { ...entry, active: false } : entry))
      }));
      return { section: 'pricing', at: Date.now(), model: `${model.deployment}/${model.model}` };
    })
};
