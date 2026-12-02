/**
 * Repository loaders: Repository Cards joined to the tenant's GitHub
 * connection by provider `repository_id`, for display only. Registration,
 * GitHub access and automatic verification stay three separate facts:
 * selection and reachability are the Card's server-derived
 * `status.repository`, and the connection only says why access is missing.
 */
import type { CardTypes } from 'wyrd-ai';
import {
  failed,
  wyrdProblem,
  type CardRef,
  type Executor,
  type GithubConnectionView,
  type Loaded,
  type Problem,
  type RegisteredCard
} from './contract.js';
import { readVersions, type VersionPage } from './cards.js';
import { fmtYaml } from './format.js';
import type { GithubIntegrationInput, RepositoryDeclareInput, RepositoryIndexInput, RepositoryPolicyInput } from './schemas.js';
import { runsWhen } from './verifier.js';

interface Context {
  readonly executor: Executor;
  readonly signal?: AbortSignal;
}
type Read<T> = Extract<Loaded<T>, { state: 'populated' | 'denied' | 'error' }>;

/** Whether the tenant's connection reaches a repository, and when not, why; `unreachable` when the reason cannot be read. */
export type RepositoryAccess = 'granted' | 'removed' | 'lost' | 'none' | 'unreachable' | 'unavailable';
/** Whether pull requests start verification: no Card, no selected version, no access, no binding, or ready. */
export type RepositoryReadiness = 'ready' | 'inactive' | 'none' | 'unselected' | 'undeclared';

/** How a fact is drawn: a glyph and a word, toned by token. */
interface FactWord {
  readonly glyph: string;
  readonly tone: 'ok' | 'warn' | 'danger' | 'muted';
  readonly word: string;
}
export const ACCESS_WORDS: Readonly<Record<RepositoryAccess, FactWord>> = {
  granted: { glyph: '✓', tone: 'ok', word: 'Granted' },
  removed: { glyph: '✕', tone: 'danger', word: 'Removed' },
  lost: { glyph: '✕', tone: 'danger', word: 'Lost' },
  none: { glyph: '○', tone: 'muted', word: 'No connection' },
  unreachable: { glyph: '✕', tone: 'danger', word: 'No access' },
  unavailable: { glyph: '○', tone: 'muted', word: 'Unavailable' }
};
export const READINESS_WORDS: Readonly<Record<RepositoryReadiness, FactWord>> = {
  ready: { glyph: '●', tone: 'ok', word: 'Ready' },
  inactive: { glyph: '⊘', tone: 'warn', word: 'Inactive' },
  none: { glyph: '○', tone: 'muted', word: 'Not configured' },
  unselected: { glyph: '○', tone: 'muted', word: 'Not selected' },
  undeclared: { glyph: '○', tone: 'muted', word: 'Not declared' }
};

/** One sentence saying why access reads as it does. */
export function accessWhy(access: RepositoryAccess, fullName: string | undefined): string {
  const name = fullName ?? 'This repository';
  return {
    granted: `The GitHub installation can read ${fullName ?? 'this repository'}.`,
    removed: `${name} is no longer selected for the installation on GitHub.`,
    lost: 'The GitHub installation is suspended or removed.',
    none: 'GitHub is not connected for this tenant.',
    unreachable: "This tenant's GitHub connection does not reach the repository.",
    unavailable: 'Repository access is unavailable.'
  }[access];
}

/** One sentence saying why automatic verification reads as it does. */
export function readinessWhy(readiness: RepositoryReadiness, bindings: number, selected?: string): string {
  return {
    ready: `${bindings} Verifier${bindings === 1 ? '' : 's'} run on pull_request.`,
    inactive: `No new executions start without GitHub access. ${bindings} binding${bindings === 1 ? '' : 's'} stay declared.`,
    none: `Selected version ${selected} has verifier = [].`,
    unselected: 'No declaration of this Repository has completed, so no version is selected.',
    undeclared: 'No Repository Card is registered for this repository.'
  }[readiness];
}

/** Access from the Card's server-derived `full_name`; the connection only explains its absence. */
function accessOf(fullName: string | null | undefined, connection: Read<GithubConnectionView>): RepositoryAccess {
  if (fullName) return 'granted';
  if (connection.state !== 'populated') return 'unreachable';
  return ({ not_connected: 'none', suspended: 'lost', active: 'removed' } as const)[connection.data.state];
}

function readinessOf(access: RepositoryAccess, selected: string | undefined, bindings: number): RepositoryReadiness {
  if (selected === undefined) return 'unselected';
  if (access !== 'granted') return 'inactive';
  return bindings === 0 ? 'none' : 'ready';
}

/** One repository: a Repository Card family, or a reachable GitHub repository with no Card. */
export interface RepositoryRow {
  readonly repositoryId?: string;
  readonly fullName?: string;
  /** The Card family: its name, version count, selected version, and the version the row opens. */
  readonly card?: { readonly name: string; readonly versions: number; readonly selected?: string; readonly opens: string };
  /** Bindings of the selected version. */
  readonly bindings: number;
  readonly access: RepositoryAccess;
  readonly readiness: RepositoryReadiness;
}

/** The Repository rows the GitHub page joins to its connection. */
export interface RepositoryJoin {
  readonly rows: readonly RepositoryRow[];
  /** Why the rows may be incomplete; repositories without a Card are then not claimed. */
  readonly partial?: string;
}

/** Rows per Repositories index page. */
const INDEX_PAGE = 50;
/** Rows the GitHub page joins: the most one listing page returns. */
const REACHABLE_PAGE = 200;

const repositoryOf = (card: RegisteredCard) => (card.status as { repository?: CardTypes.RepositoryStatus } | undefined)?.repository;
const specOf = (card: RegisteredCard) => card.spec as CardTypes.RepositorySpec;

async function readConnection(context: Context): Promise<Read<GithubConnectionView>> {
  const [connection] = await context.executor.run([{ op: 'github.get_connection' }], context.signal);
  return connection.ok ? { state: 'populated', data: connection.value } : failed(connection.problem);
}

async function readRepositories(query: CardTypes.ListRepositoriesRequest, context: Context): Promise<Read<CardTypes.ListRepositoriesResponse>> {
  const [page] = await context.executor.run([{ op: 'cards.repositories', ...query }], context.signal);
  return page.ok ? { state: 'populated', data: page.value } : failed(page.problem);
}

/** One server listing row; access comes from the row's `full_name`, and the connection only says why it is missing. */
function rowOf(entry: CardTypes.RepositoryEntry, connection: Read<GithubConnectionView>): RepositoryRow {
  const ids = { ...(entry.repository_id ? { repositoryId: entry.repository_id } : {}), ...(entry.full_name ? { fullName: entry.full_name } : {}) };
  if (!entry.name) return { ...ids, bindings: 0, access: 'granted', readiness: 'undeclared' };
  const card = { name: entry.name, versions: entry.versions, opens: entry.opens ?? '', ...(entry.selected_version ? { selected: entry.selected_version } : {}) };
  return { ...ids, card, bindings: entry.bindings, access: accessOf(entry.full_name, connection), readiness: entry.readiness };
}

/** The connection and one Repository listing page, read at once in one executor batch. */
async function listRepositories(
  query: CardTypes.ListRepositoriesRequest,
  context: Context
): Promise<{ readonly connection: Read<GithubConnectionView>; readonly page: Read<CardTypes.ListRepositoriesResponse> }> {
  const [connection, page] = await context.executor.run([{ op: 'github.get_connection' }, { op: 'cards.repositories', ...query }], context.signal);
  return {
    connection: connection.ok ? { state: 'populated', data: connection.value as GithubConnectionView } : failed(connection.problem),
    page: page.ok ? { state: 'populated', data: page.value as CardTypes.ListRepositoriesResponse } : failed(page.problem)
  };
}

/** Props of `RepositoryIndex`. */
export interface RepositoryIndexProps {
  readonly input: RepositoryIndexInput;
  readonly result: Loaded<{
    /** This page of the rows the search and Show choice keep, of `total` across pages. */
    readonly rows: readonly RepositoryRow[];
    readonly total: number;
    /** The cursor of the next page, absent on the last. */
    readonly next?: string;
    /** The connection read on its own: a refusal never hides the Cards. */
    readonly connection: Read<GithubConnectionView>;
  }>;
}

/** Load one Repositories index page: the server's joined listing, narrowed there by the search text and Show choice, beside the connection. */
export async function loadRepositoryIndex(input: RepositoryIndexInput, context: Context): Promise<RepositoryIndexProps> {
  const query = input.query?.trim();
  const { connection, page } = await listRepositories(
    { ...(query ? { query } : {}), ...(input.show ? { show: input.show } : {}), limit: INDEX_PAGE, ...(input.cursor ? { cursor: input.cursor } : {}) },
    context
  );
  if (page.state !== 'populated') return { input, result: page };
  const rows = page.data.items.map((entry) => rowOf(entry, connection));
  return { input, result: { state: 'populated', data: { rows, total: page.data.total, ...(page.data.next_cursor ? { next: page.data.next_cursor } : {}), connection } } };
}

/** One declared binding of the viewed version. */
export interface RepositoryBinding {
  /** The Verifier's name, or the authored reference when it is not an exact Card. */
  readonly name: string;
  readonly version?: string;
  /** The exact Verifier Card, when the binding pins one. */
  readonly ref?: CardRef;
  readonly startsOn: string;
  /** Whether this binding starts executions: only the selected version's bindings can. */
  readonly state: 'active' | 'inactive · no access' | 'not selected';
}

/** Props of `RepositoryPolicy`. */
export interface RepositoryPolicyProps {
  readonly input: RepositoryPolicyInput;
  readonly result: Loaded<{
    readonly card: RegisteredCard;
    /** Once the version chooser is open, its page of the family's versions, highest first. */
    readonly versions?: Read<VersionPage>;
    /** Whether the viewed version is the family's selected policy, and which version is. */
    readonly selected: boolean;
    readonly selectedVersion?: string;
    readonly fullName?: string;
    /** Granted when the Card's status names the repository, else unavailable: this page does not say why. */
    readonly access: RepositoryAccess;
    /** Readiness of the selected policy; absent when the Card carries no Repository status. */
    readonly readiness?: RepositoryReadiness;
    /** Bindings of the selected policy; absent when the Card carries no Repository status. */
    readonly selectedBindings?: number;
    readonly bindings: readonly RepositoryBinding[];
    /** The shown declaration text: the returned Card as YAML, or its `wyrd.toml` projection. */
    readonly declaration: string;
  }>;
}

const exact = (verifier: CardTypes.VerificationBinding['verifier']): CardRef | undefined =>
  typeof verifier === 'object' && 'version' in verifier && typeof verifier.version === 'string' ? { kind: 'Verifier', name: verifier.name, version: verifier.version } : undefined;

/** The `wyrd.toml` a declaration of these verifier entries is written as. */
function toml(lead: readonly string[], verifiers: readonly string[]): string {
  return [...lead, '[repository.verified_by]', ...(verifiers.length ? ['verifier = [', ...verifiers.map((each) => `  ${each},`), ']'] : ['verifier = []']), 'runs_on = { kind = "pull_request" }'].join('\n');
}

/** A Card's bindings as `wyrd.toml`, when every one pins an exact Verifier on pull requests; the file's own text is not retained. */
function projectToml(card: RegisteredCard): string {
  const bindings = specOf(card).verified_by ?? [];
  const identity = `Repository/${card.metadata.name}@${card.metadata.version}`;
  const refs = bindings.map((binding) => (runsWhen(binding.runs_on) === 'runs_on: pull_request' ? exact(binding.verifier) : undefined));
  if (refs.some((each) => each === undefined)) return `# ${identity} has a binding wyrd.toml cannot express. Read the Card YAML.`;
  return toml(
    [`# Projection of ${identity}, not the declared file.`],
    refs.map((each) => `{ kind = "Verifier", name = ${JSON.stringify(each!.name)}, version = ${JSON.stringify(each!.version)} }`)
  );
}

/**
 * Load one exact Repository Card version: its bindings, whether it is the
 * selected policy, and access, all from the one exact Card read and its
 * server-derived `status.repository`; no connection is read. A refused Card
 * issues no further read; only an open version chooser reads one page of the
 * family's versions.
 */
export async function loadRepositoryPolicy(input: RepositoryPolicyInput, context: Context): Promise<RepositoryPolicyProps> {
  const [read] = await context.executor.run([{ op: 'cards.get_by_ref', card_ref: input.cardRef }], context.signal);
  if (!read.ok) return { input, result: failed(read.problem) };
  const { card } = read.value;
  if (card.kind !== 'Repository')
    return { input, result: { state: 'error', problem: wyrdProblem('validation', `${input.cardRef.name}@${input.cardRef.version} is a ${card.kind} Card, not a Repository`) } };
  const status = repositoryOf(card);
  const selectedVersion = status?.selected_version ?? undefined;
  const selected = status?.selected === true;
  const versions = input.chooser ? await readVersions({ kind: 'Repository', name: card.metadata.name }, input.chooser.cursor, context) : undefined;
  const access = status?.full_name ? 'granted' : 'unavailable';
  const selectedBindings = status?.selected_bindings ?? undefined;
  const readiness = status ? readinessOf(access, selectedVersion, selectedBindings ?? 0) : undefined;
  const state = !selected ? 'not selected' : access === 'granted' ? 'active' : 'inactive · no access';
  const bindings = (specOf(card).verified_by ?? []).map((binding): RepositoryBinding => {
    const ref = exact(binding.verifier);
    return { name: ref?.name ?? (typeof binding.verifier === 'string' ? binding.verifier : 'sibling Verifier'), ...(ref ? { version: ref.version, ref } : {}), startsOn: runsWhen(binding.runs_on), state };
  });
  return {
    input,
    result: {
      state: 'populated',
      data: {
        card,
        ...(versions ? { versions } : {}),
        selected,
        ...(selectedVersion ? { selectedVersion } : {}),
        ...(status?.full_name ? { fullName: status.full_name } : {}),
        access,
        ...(readiness ? { readiness } : {}),
        ...(selectedBindings === undefined ? {} : { selectedBindings }),
        bindings,
        declaration: input.declaration === 'toml' ? projectToml(card) : fmtYaml(card)
      }
    }
  };
}

/** Props of `RepositoryDeclare`. */
export interface RepositoryDeclareProps {
  readonly input: RepositoryDeclareInput;
  readonly result: Loaded<{ readonly repositoryId: string; readonly fullName: string; readonly host: string; readonly toml: string }>;
}

/**
 * Load one reachable GitHub repository that has no Repository Card: the
 * connection, then the listing's row for that id. An id the connection does
 * not reach, or one a Card already names, is not found and names no
 * repository; a refused connection is the result and reads no Card.
 */
export async function loadRepositoryDeclare(input: RepositoryDeclareInput, context: Context): Promise<RepositoryDeclareProps> {
  const connection = await readConnection(context);
  if (connection.state !== 'populated') return { input, result: connection };
  const page = await readRepositories({ repository_id: input.repositoryId, show: 'undeclared', limit: 1 }, context);
  if (page.state !== 'populated') return { input, result: page };
  const row = page.data.items.find((each) => !each.name && each.repository_id === input.repositoryId);
  if (!row?.full_name) return { input, result: { state: 'error', problem: wyrdProblem('notFound', 'No reachable GitHub repository without a Repository Card has this id') } };
  return {
    input,
    result: {
      state: 'populated',
      data: {
        repositoryId: input.repositoryId,
        fullName: row.full_name,
        host: connection.data.host,
        toml: toml(['# wyrd.toml at the repository root. provider, host and repository_id', '# are inferred from origin and verified by the server.'], ['"./review/pr-review.yaml"'])
      }
    }
  };
}

/** Props of `GithubIntegration`. */
export interface GithubIntegrationProps {
  readonly input: GithubIntegrationInput;
  readonly result: Loaded<{
    readonly connection: GithubConnectionView;
    /** Repository Cards joined to the reachable repositories; a refusal leaves registration unclaimed. */
    readonly cards: Read<RepositoryJoin>;
  }>;
}

/** Load the tenant's GitHub connection, then one listing page of the Repository rows its repositories are joined to. A refused or unconfigured connection is the result and reads no Card. */
export async function loadGithubIntegration(input: GithubIntegrationInput, context: Context): Promise<GithubIntegrationProps> {
  const connection = await readConnection(context);
  if (connection.state !== 'populated') return { input, result: connection };
  const page = await readRepositories({ reachable: true, limit: REACHABLE_PAGE }, context);
  const cards: Read<RepositoryJoin> =
    page.state === 'populated'
      ? {
          state: 'populated',
          data: { rows: page.data.items.map((entry) => rowOf(entry, connection)), ...(page.data.next_cursor ? { partial: `Showing the first ${REACHABLE_PAGE} repositories.` } : {}) }
        }
      : page;
  return { input, result: { state: 'populated', data: { connection: connection.data, cards } } };
}

/**
 * The provider identity of the Repository Card family `name`: its configured
 * host and stable repository id, read from one registered version. A family
 * keeps one repository, so any readable version names it. Two registry reads;
 * a host resolves an old name-only pull request link once, never per row.
 *
 * # Errors
 *
 * The refusal of either read, or not found when no version is readable or a
 * version carries no provider identity.
 */
export async function resolveRepository(name: string, context: Context): Promise<{ readonly host: string; readonly repository_id: string } | Problem> {
  const [listed] = await context.executor.run([{ op: 'cards.list', kind: 'Repository', name, include_prerelease: true, limit: 1 }], context.signal);
  if (!listed.ok) return listed.problem;
  const [version] = listed.value.items;
  if (!version) return wyrdProblem('notFound', `No readable Repository Card is named ${name}.`);
  const [read] = await context.executor.run([{ op: 'cards.get_by_ref', card_ref: { kind: 'Repository', name, version: version.version } }], context.signal);
  if (!read.ok) return read.problem;
  const { host, repository_id } = specOf(read.value.card);
  return host && repository_id ? { host, repository_id } : wyrdProblem('notFound', `Repository ${name}@${version.version} names no provider repository.`);
}
