/**
 * What the Gateway's stored policies mean to the person editing them: how a
 * subject, target or model is addressed, which quota belongs to which budget,
 * and the checks a draft passes before it is sent. The server checks every
 * save again.
 */
import type {
  FallbackRule,
  FallbackScope,
  GatewayBudget,
  GatewayCapturePolicy,
  GatewayCapturePolicyWrite,
  GatewayControlsView,
  GatewayDeploymentState,
  GatewayFallbackPolicy,
  GatewayLimit,
  GatewayOperation,
  GatewayPayloadField,
  GatewayPolicySubject,
  GatewayPolicyTarget,
  GatewayPriceRate,
  GatewayQuotaView,
  ModelRef,
  PrincipalChoice,
  ProviderAdapter,
  ProviderDeployment,
} from '@spa/generated/contracts';

/* ── Addresses ─────────────────────────────────────────────────────────── */

/** What a caller writes to reach one model → "agent-prod/gpt-4.1". */
export const modelAddress = ({ deployment, model }: ModelRef): string => `${deployment}/${model}`;

/** A `<deployment>/<model>` address, whose model may itself contain "/"; null when it is not one. */
export function parseModelAddress(address: string): ModelRef | null {
  const text = address.trim();
  const slash = text.indexOf('/');
  if (slash < 1 || slash === text.length - 1) return null;
  return { deployment: text.slice(0, slash), model: text.slice(slash + 1) };
}

export function subjectKey(subject: GatewayPolicySubject): string {
  if (subject === 'tenant') return 'tenant';
  return 'role' in subject ? `role:${subject.role.role_name}` : `principal:${subject.principal.principal_id}`;
}

export function targetLabel(target: GatewayPolicyTarget): string {
  if (target === 'all') return 'All deployments';
  return 'deployment' in target ? target.deployment.deployment : modelAddress(target.model.model);
}

/** The same for equal targets only: a deployment's name never contains "/", and a model's address always does. */
const coverageKey = (rule: { readonly subject: GatewayPolicySubject; readonly target: GatewayPolicyTarget }) =>
  JSON.stringify([subjectKey(rule.subject), rule.target === 'all' ? null : targetLabel(rule.target)]);

/** At most one limit may cover a subject and target. */
export const limitKey = (limit: Pick<GatewayLimit, 'subject' | 'target'>): string => coverageKey(limit);

/** At most one budget may cover a subject, target and UTC period. */
export const budgetKey = (budget: Pick<GatewayBudget, 'subject' | 'target' | 'period'>): string =>
  `${budget.period} ${coverageKey(budget)}`;

/** The principals the stored limits and budgets name, each once. */
export function namedPrincipals(view: Pick<GatewayControlsView, 'limits' | 'budgets'>): string[] {
  const subjects: readonly GatewayPolicySubject[] = [...view.limits, ...view.budgets].map(({ subject }) => subject);
  return [
    ...new Set(
      subjects.flatMap((subject) =>
        subject !== 'tenant' && 'principal' in subject ? [subject.principal.principal_id] : [],
      ),
    ),
  ];
}

/* ── Who and what a rule covers ────────────────────────────────────────── */

/** `unresolved` is a stored principal nobody has yet said is a User or a Service account. */
export type SubjectKind = 'workspace' | 'role' | 'service' | 'user' | 'unresolved';
export type TargetKind = 'all' | 'deployment' | 'model';

/** A subject and target as they are edited: every choice made so far is kept, whichever kind is picked. */
export interface CoverageDraft {
  readonly who: SubjectKind;
  readonly role: string;
  readonly principal: string;
  readonly what: TargetKind;
  readonly deployment: string;
  readonly model: string;
}

export function coverageDraft(
  rule: { readonly subject: GatewayPolicySubject; readonly target: GatewayPolicyTarget } | null,
): CoverageDraft {
  const { subject, target } = rule ?? { subject: 'tenant', target: 'all' };
  const principal = subject !== 'tenant' && 'principal' in subject ? subject.principal.principal_id : '';
  return {
    who: subject === 'tenant' ? 'workspace' : principal === '' ? 'role' : 'unresolved',
    role: subject !== 'tenant' && 'role' in subject ? subject.role.role_name : '',
    principal,
    what: target === 'all' ? 'all' : 'deployment' in target ? 'deployment' : 'model',
    deployment: target !== 'all' && 'deployment' in target ? target.deployment.deployment : '',
    model: target !== 'all' && 'model' in target ? modelAddress(target.model.model) : '',
  };
}

/** `draft` with its stored principal's kind, once `principals` holds it. */
export function resolveSubject(draft: CoverageDraft, principals: readonly PrincipalChoice[]): CoverageDraft {
  if (draft.who !== 'unresolved') return draft;
  const found = principals.find(({ principal_id }) => principal_id === draft.principal);
  return found ? { ...draft, who: found.kind === 'service' ? 'service' : 'user' } : draft;
}

/** The subject and target `draft` names; each is null while its choice is incomplete. */
export function coverage(draft: CoverageDraft): { readonly subject: GatewayPolicySubject | null; readonly target: GatewayPolicyTarget | null } {
  const model = parseModelAddress(draft.model);
  return {
    subject:
      draft.who === 'workspace'
        ? 'tenant'
        : draft.who === 'role'
          ? draft.role === '' ? null : { role: { role_name: draft.role } }
          : draft.principal === '' ? null : { principal: { principal_id: draft.principal } },
    target:
      draft.what === 'all'
        ? 'all'
        : draft.what === 'deployment'
          ? draft.deployment === '' ? null : { deployment: { deployment: draft.deployment } }
          : model && { model: { model } },
  };
}

/* ── Budgets ───────────────────────────────────────────────────────────── */

/** The consumption this server reports for one stored budget; undefined when it reports none. */
export function budgetQuota(quotas: readonly GatewayQuotaView[], budget: GatewayBudget): GatewayQuotaView | undefined {
  const key = budgetKey(budget);
  return quotas.find(({ scope }) => 'budget' in scope && budgetKey(scope.budget) === key);
}

/**
 * Whether the known cost has reached `budget`; false while the cost is unknown.
 * Compared digit for digit, because a float cannot tell apart amounts the server can.
 */
export function isExhausted(budget: GatewayBudget, quota: GatewayQuotaView | undefined): boolean {
  if (quota?.consumed == null) return false;
  // The server keeps at most 64 characters of an amount, so 64 places hold every fraction.
  const units = (amount: string) => {
    const [whole, fraction = ''] = amount.split('.');
    return BigInt(whole + fraction.padEnd(64, '0'));
  };
  return units(quota.consumed) >= units(budget.amount);
}

/** An amount a budget may have: a positive plain decimal of any precision the server stores. */
export const isBudgetAmount = (text: string): boolean => /^\d+(\.\d+)?$/.test(text) && /[1-9]/.test(text) && text.length <= 64;

/** When the current UTC day or month ends. */
export function periodReset(period: GatewayBudget['period'], now = new Date()): Date {
  const [year, month, day] = [now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate()];
  return new Date(period === 'calendar_month_utc' ? Date.UTC(year, month + 1, 1) : Date.UTC(year, month, day + 1));
}

/* ── Fallback ──────────────────────────────────────────────────────────── */

export const OPERATION_LABEL: Readonly<Record<GatewayOperation, string>> = {
  chat_completions: 'Chat Completions',
  responses: 'Responses',
  embeddings: 'Embeddings',
  images: 'Images',
  audio: 'Audio',
  batches: 'Batches',
  system_one: 'System One',
  decisions: 'Decisions',
};

/** One fallback rule as it is edited: model addresses stay text until the rule is saved. */
export interface FallbackDraft {
  readonly scope: 'global' | 'model' | GatewayOperation;
  /** The model the rule is for, when `scope` is `model`. */
  readonly model: string;
  readonly candidates: readonly string[];
}

export function fallbackDrafts(policy: GatewayFallbackPolicy): FallbackDraft[] {
  return policy.rules.map(({ scope, candidates }) => ({
    scope: scope === 'global' ? 'global' : 'operation' in scope ? scope.operation.operation : 'model',
    model: scope !== 'global' && 'model' in scope ? modelAddress(scope.model.model) : '',
    candidates: candidates.map(modelAddress),
  }));
}

/** The policy `drafts` describe, or the first reason they do not describe one. */
export function fallbackPolicy(
  drafts: readonly FallbackDraft[],
): { readonly policy: GatewayFallbackPolicy } | { readonly rule: number; readonly reason: string } {
  const scopes = new Set<string>();
  const rules: FallbackRule[] = [];
  for (const [rule, draft] of drafts.entries()) {
    const model = draft.scope === 'model' ? parseModelAddress(draft.model) : null;
    const scope: FallbackScope | null =
      draft.scope === 'global' ? 'global' : draft.scope === 'model' ? model && { model: { model } } : { operation: { operation: draft.scope } };
    if (!scope) return { rule, reason: 'Name the model as deployment/model.' };
    const key = model ? `model:${modelAddress(model)}` : draft.scope;
    if (scopes.has(key)) return { rule, reason: 'Another rule already covers these calls.' };
    scopes.add(key);
    if (draft.candidates.length === 0) return { rule, reason: 'Add a candidate, or remove the rule.' };
    const candidates = draft.candidates.map(parseModelAddress);
    if (!candidates.every((candidate) => candidate !== null)) {
      return { rule, reason: 'Name every candidate as deployment/model.' };
    }
    const addresses = candidates.map(modelAddress);
    if (new Set(addresses).size !== addresses.length) return { rule, reason: 'A candidate is listed twice.' };
    if (model && addresses.includes(modelAddress(model))) return { rule, reason: 'A model cannot fall back to itself.' };
    rules.push({ scope, candidates });
  }
  return { policy: { rules } };
}

/* ── Prices ────────────────────────────────────────────────────────────── */

/** The rates the Pricing table shows, each in its own column. */
export const PRICE_DIMENSIONS = [
  { dimension: 'input_tokens', label: 'Input' },
  { dimension: 'output_tokens', label: 'Output' },
  { dimension: 'cache_read_input_tokens', label: 'Cached input' },
] as const;

/** How many places a price per unit moves to become one per million tokens. */
const PLACES_TO_MILLION: Readonly<Record<string, number>> = { tokens: 6, '1k_tokens': 3, '1m_tokens': 0 };

/** What a dimension costs per million tokens at its lowest tier, to the last digit; null when no token rate names it. */
export function perMillion(rates: readonly GatewayPriceRate[], dimension: string): string | null {
  const [rate] = rates
    .filter((each) => each.dimension === dimension && Object.hasOwn(PLACES_TO_MILLION, each.unit))
    .toSorted((a, b) => (a.min_input_tokens ?? 0) - (b.min_input_tokens ?? 0));
  if (!rate) return null;
  // Moving the decimal point keeps digits a float would round away.
  const places = PLACES_TO_MILLION[rate.unit];
  const [whole, fraction = ''] = rate.price.split('.');
  const digits = fraction.padEnd(places, '0');
  const units = `${whole}${digits.slice(0, places)}`.replace(/^0+(?=\d)/, '');
  const rest = digits.slice(places).replace(/0+$/, '');
  return rest === '' ? units : `${units}.${rest}`;
}

/** Whether a price holds rates the three-column editor cannot express: a tier, or another dimension. */
export const hasOtherRates = (rates: readonly GatewayPriceRate[]): boolean =>
  rates.some(
    ({ dimension, min_input_tokens, unit }) =>
      (min_input_tokens ?? 0) > 0 ||
      !Object.hasOwn(PLACES_TO_MILLION, unit) ||
      !PRICE_DIMENSIONS.some((shown) => shown.dimension === dimension),
  );

/* ── Deployments ───────────────────────────────────────────────────────── */

export function adapterLabel(adapter: ProviderAdapter): string {
  if (typeof adapter !== 'string') return 'vertex' in adapter ? 'Google Vertex' : 'OpenAI-compatible';
  return {
    openai: 'OpenAI',
    anthropic: 'Anthropic',
    gemini: 'Google Gemini',
    jev: 'Jev',
    deepseek: 'DeepSeek',
    grok: 'xAI Grok',
    mistral: 'Mistral',
    meta: 'Meta',
  }[adapter];
}

/** The credential a deployment authenticates with, if it needs one. */
export function credentialName({ auth }: Pick<ProviderDeployment, 'auth'>): string | null {
  if (auth === 'none') return null;
  return 'bearer' in auth ? auth.bearer.credential : auth.api_key_header.credential;
}

/** Whether a deployment admits calls. One whose credential is missing or revoked cannot reach its provider at all. */
export function deploymentStatus({ deployment, credential_state, cooling_down }: GatewayDeploymentState): {
  readonly tone: 'ok' | 'warn' | 'danger';
  readonly label: 'Admitting calls' | 'Cooling down' | 'Refusing calls';
} {
  if (credentialName(deployment) !== null && credential_state !== 'active') return { tone: 'danger', label: 'Refusing calls' };
  return cooling_down ? { tone: 'warn', label: 'Cooling down' } : { tone: 'ok', label: 'Admitting calls' };
}

/* ── Capture ───────────────────────────────────────────────────────────── */

/** The content a policy records; Disabled and Metadata both record none. */
export const capturedFields = ({ mode, payload_fields }: GatewayCapturePolicy): readonly GatewayPayloadField[] =>
  mode === 'payload' ? payload_fields : [];

/** The policy that records exactly `fields` beside each call's metadata. */
export const captureWrite = (fields: readonly GatewayPayloadField[]): GatewayCapturePolicyWrite => ({
  mode: fields.length > 0 ? 'payload' : 'metadata',
  payload_fields: fields,
});
