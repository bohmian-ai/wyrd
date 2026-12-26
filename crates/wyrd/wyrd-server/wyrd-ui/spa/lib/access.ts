/**
 * What one role contributes at one scope, worked out from the permission
 * catalog and role already loaded, and the wording of scopes, sources and
 * operations. A preview only explains a choice: Rust compiles and validates
 * every assignment itself.
 */
import type {
  AccountAuthentication,
  BuiltinTool,
  CardKind,
  GrantSource,
  Operation,
  PermissionCatalogEntry,
  PermissionScope,
  PermissionScopeKind,
  PrincipalSummary,
  RoleView,
  ScopedRoleAssignment,
  WorkloadRestriction,
} from '@spa/generated/contracts';

export const CARD_KINDS = [
  'Repository',
  'Service',
  'Verifier',
  'Agent',
  'Model',
  'Prompt',
  'Data',
  'Artifact',
  'Experiment',
  'Mcp',
] as const satisfies readonly CardKind[];

export const SIGN_IN_LABEL: Record<AccountAuthentication, string> = { google: 'Google', github: 'GitHub', password: 'Password', sso: 'Company SSO' };

/** `resource:action` of one operation; the workspace administrator's bundle reads `*`. */
export function operationName({ resource, action }: Pick<Operation, 'resource' | 'action'>): string {
  const word = (part: unknown) => (typeof part === 'string' ? part : 'any_of');
  return resource === 'wildcard' && action === 'wildcard' ? '*' : `${word(resource)}:${word(action)}`;
}

/** How many operations a role carries, in words. */
export function operationCount(role: RoleView): string {
  if (role.operations.some((operation) => operationName(operation) === '*')) return 'All operations';
  return `${role.operations.length} operation${role.operations.length === 1 ? '' : 's'}`;
}

/** What a scope covers, in words. */
export function scopeLabel(scope: PermissionScope): string {
  if (scope === 'all') return 'Whole workspace';
  if ('card' in scope) {
    if ('family' in scope.card) return `${scope.card.family.kind} / ${scope.card.family.name} · All versions`;
    return `${scope.card.version.kind} / ${scope.card.version.name} · Version ${scope.card.version.uid}`;
  }
  if ('bifrost' in scope) {
    if ('schema' in scope.bifrost) return `Bifrost schema / ${scope.bifrost.schema.catalog}.${scope.bifrost.schema.schema}`;
    return `Bifrost table / ${scope.bifrost.table.catalog}.${scope.bifrost.table.schema} · ${scope.bifrost.table.table_uid}`;
  }
  if ('gateway' in scope) {
    if ('deployment' in scope.gateway) return `Gateway deployment / ${scope.gateway.deployment.deployment}`;
    return `Gateway model / ${scope.gateway.model.deployment} / ${scope.gateway.model.model}`;
  }
  if ('destination' in scope) return `Destination / ${scope.destination}`;
  if ('connection' in scope) return `Connection / ${scope.connection}`;
  if ('github_connection' in scope) return `GitHub connection / ${scope.github_connection}`;
  if ('analytics' in scope) return `Saved analytics / ${scope.analytics}`;
  return typeof scope.tool === 'string' ? `Tool / ${scope.tool}` : `MCP tool / ${scope.tool.mcp_card_uid} / ${scope.tool.tool}`;
}

/** Who controls a grant. Only a direct one can be removed here. */
export function sourceLabel(source: GrantSource): string {
  if (source.kind === 'group') return `Group · ${source.name}`;
  return source.kind === 'provider' ? 'Company sign-in' : 'Direct';
}

/** How an account is named: display name, else username or account name, else email. */
export const accountLabel = (account: PrincipalSummary) => account.display_name ?? account.name ?? account.email ?? 'Account';

/** The Service family an account may run as, or `null` when it is unrestricted. */
export const runtimeFamily = (restriction: WorkloadRestriction | null | undefined) => (restriction?.mode === 'family' ? restriction.name : null);

/* ── Scope drafts ──────────────────────────────────────────────────────── */

export type ScopeType =
  | 'all'
  | 'card_family'
  | 'card_version'
  | 'destination'
  | 'connection'
  | 'gateway_deployment'
  | 'gateway_model'
  | 'bifrost_schema'
  | 'bifrost_table'
  | 'github_connection'
  | 'analytics'
  | 'tool'
  | 'mcp_tool';

const BUILTIN_TOOLS = [
  'cards.list',
  'cards.get',
  'bifrost.list_tables',
  'bifrost.describe_table',
  'bifrost.query',
  'fs.list',
  'fs.read',
  'fs.search',
  'fs.extract',
  'fs.write',
  'code.run',
  'publish',
  'artifacts.list_files',
  'artifacts.download',
  'artifacts.open',
  'experiments.search_runs',
  'experiments.list_artifacts',
] as const satisfies readonly BuiltinTool[];

type ScopeField = {
  readonly key: string;
  readonly label: string;
  readonly hint?: string;
  readonly initial?: string;
  /** The only values it takes; free text otherwise. */
  readonly choices?: readonly string[];
};

const CATALOG: ScopeField = { key: 'catalog', label: 'Catalog', initial: 'bifrost' };
const DEPLOYMENT: ScopeField = { key: 'deployment', label: 'Deployment' };

/** Every scope a role can be assigned at, with the text fields that identify its target. */
export const SCOPE_TYPES: readonly { readonly value: ScopeType; readonly label: string; readonly fields: readonly ScopeField[] }[] = [
  { value: 'all', label: 'Whole workspace', fields: [] },
  { value: 'card_family', label: 'Card · All versions', fields: [{ key: 'name', label: 'Card name', hint: 'Includes versions registered later.' }] },
  {
    value: 'card_version',
    label: 'Card · One version',
    fields: [
      { key: 'name', label: 'Card name' },
      { key: 'uid', label: 'Card UID', hint: 'Later versions are not included.' },
    ],
  },
  { value: 'destination', label: 'Notification destination', fields: [{ key: 'id', label: 'Destination ID' }] },
  { value: 'connection', label: 'Notification connection', fields: [{ key: 'id', label: 'Connection ID' }] },
  { value: 'gateway_deployment', label: 'Gateway deployment', fields: [DEPLOYMENT] },
  { value: 'gateway_model', label: 'Gateway model', fields: [DEPLOYMENT, { key: 'model', label: 'Model' }] },
  { value: 'bifrost_schema', label: 'Bifrost schema', fields: [CATALOG, { key: 'schema', label: 'Schema' }] },
  { value: 'bifrost_table', label: 'Bifrost table', fields: [CATALOG, { key: 'schema', label: 'Schema' }, { key: 'uid', label: 'Table UID' }] },
  { value: 'github_connection', label: 'GitHub connection', fields: [{ key: 'id', label: 'Connection ID' }] },
  { value: 'analytics', label: 'Saved analytics', fields: [{ key: 'id', label: 'Saved item ID' }] },
  { value: 'tool', label: 'Built-in tool', fields: [{ key: 'tool', label: 'Tool', choices: BUILTIN_TOOLS, initial: BUILTIN_TOOLS[0] }] },
  {
    value: 'mcp_tool',
    label: 'MCP tool',
    fields: [
      { key: 'uid', label: 'Mcp Card UID' },
      { key: 'tool', label: 'Tool' },
    ],
  },
];

/** A scope as it is being typed. `text` holds the fields of the chosen type only. */
export type ScopeDraft = { readonly type: ScopeType; readonly kind: CardKind; readonly text: Readonly<Record<string, string>> };

export const scopeFields = (type: ScopeType) => SCOPE_TYPES.find((one) => one.value === type)?.fields ?? [];

/** A blank draft of `type`, its fields at their initial text. */
export function blankScope(type: ScopeType, kind: CardKind = 'Repository'): ScopeDraft {
  return { type, kind, text: Object.fromEntries(scopeFields(type).map((field) => [field.key, field.initial ?? ''])) };
}

/** The scope a draft names, or `null` until every field is filled. */
export function draftedScope({ type, kind, text }: ScopeDraft): PermissionScope | null {
  if (scopeFields(type).some((field) => !text[field.key]?.trim())) return null;
  const at = (key: string) => (text[key] ?? '').trim();
  switch (type) {
    case 'all':
      return 'all';
    case 'card_family':
      return { card: { family: { kind, name: at('name') } } };
    case 'card_version':
      return { card: { version: { kind, name: at('name'), uid: at('uid') } } };
    case 'destination':
      return { destination: at('id') };
    case 'connection':
      return { connection: at('id') };
    case 'gateway_deployment':
      return { gateway: { deployment: { deployment: at('deployment') } } };
    case 'gateway_model':
      return { gateway: { model: { deployment: at('deployment'), model: at('model') } } };
    case 'bifrost_schema':
      return { bifrost: { schema: { catalog: at('catalog'), schema: at('schema') } } };
    case 'bifrost_table':
      return { bifrost: { table: { catalog: at('catalog'), schema: at('schema'), table_uid: at('uid') } } };
    case 'github_connection':
      return { github_connection: at('id') };
    case 'analytics':
      return { analytics: at('id') };
    case 'tool': {
      const tool = BUILTIN_TOOLS.find((name) => name === at('tool'));
      return tool ? { tool } : null;
    }
    case 'mcp_tool':
      return { tool: { mcp_card_uid: at('uid'), tool: at('tool') } };
  }
}

/* ── Preview ───────────────────────────────────────────────────────────── */

/** The scope kinds a draft satisfies. A Card of the right kind also satisfies the Verifier-only or Service-only kind. */
function satisfied({ type, kind }: ScopeDraft): readonly PermissionScopeKind[] {
  if (type === 'card_family' || type === 'card_version') {
    return ['card', ...(kind === 'Verifier' ? (['verifier_card'] as const) : []), ...(kind === 'Service' ? (['service_card'] as const) : [])];
  }
  if (type === 'gateway_deployment' || type === 'gateway_model') return ['gateway'];
  if (type === 'bifrost_schema' || type === 'bifrost_table') return ['bifrost'];
  return [type === 'mcp_tool' ? 'tool' : type];
}

const NEEDS: Record<PermissionScopeKind, string> = {
  all: 'the whole workspace',
  card: 'a Card',
  verifier_card: 'a Verifier Card',
  service_card: 'a Service Card',
  bifrost: 'a Bifrost schema or table',
  gateway: 'a Gateway deployment or model',
  tool: 'a tool',
  analytics: 'a saved analytics item',
  destination: 'a notification destination',
  connection: 'a notification connection',
  github_connection: 'a GitHub connection',
};

export type PreviewedOperation = { readonly name: string; readonly label: string; readonly reason?: string };
export type GrantPreview = { readonly granted: readonly PreviewedOperation[]; readonly excluded: readonly PreviewedOperation[] };

/**
 * Splits a role's operations into those an assignment at `scope` grants and
 * those it leaves out, with why. An operation outside the catalog, such as the
 * administrator's `*`, applies to the whole workspace only, as in Rust.
 */
export function previewGrant(role: RoleView, scope: ScopeDraft, catalog: readonly PermissionCatalogEntry[]): GrantPreview {
  const kinds = satisfied(scope);
  const granted: PreviewedOperation[] = [];
  const excluded: PreviewedOperation[] = [];
  for (const operation of role.operations) {
    const name = operationName(operation);
    const entry = catalog.find((one) => operationName(one) === name);
    const compatible = entry?.compatible_scopes ?? ['all'];
    const label = entry?.label ?? (name === '*' ? 'Administer the workspace' : name);
    if (compatible.some((kind) => kinds.includes(kind))) granted.push({ name, label });
    else excluded.push({ name, label, reason: `Applies only to ${compatible.map((kind) => NEEDS[kind]).join(' or ')}.` });
  }
  return { granted, excluded };
}

/** The assignment to submit, or `null` while the choice is incomplete or grants nothing. */
export function assignmentOf(role: RoleView | undefined, draft: ScopeDraft, preview: GrantPreview | null): ScopedRoleAssignment | null {
  const scope = draftedScope(draft);
  return role && scope && preview?.granted.length ? { role: role.name, scope } : null;
}

/* ── Permission groups ─────────────────────────────────────────────────── */

const GROUPS: readonly (readonly [string, readonly string[]])[] = [
  ['Cards & verification', ['cards', 'executions', 'artifacts', 'verifier', 'services', 'policy']],
  ['Notifications', ['destinations', 'connections']],
  ['Gateway', ['gateway', 'gateway_payload']],
  ['Data & analytics', ['bifrost_table', 'table_expiration', 'bifrost_record', 'bifrost_query', 'analytics', 'rum_source']],
  ['Tools', ['tool']],
];

/** Custom-role permissions under the heading a reader would look for them; anything unlisted is administration. */
export function permissionGroups(catalog: readonly PermissionCatalogEntry[]): { name: string; permissions: PermissionCatalogEntry[] }[] {
  const groupOf = (entry: PermissionCatalogEntry) => GROUPS.find(([, resources]) => resources.includes(String(entry.resource)))?.[0] ?? 'Administration';
  const eligible = catalog.filter((entry) => entry.custom_role_eligible);
  return [...GROUPS.map(([name]) => name), 'Administration']
    .map((name) => ({ name, permissions: eligible.filter((entry) => groupOf(entry) === name) }))
    .filter((group) => group.permissions.length > 0);
}
