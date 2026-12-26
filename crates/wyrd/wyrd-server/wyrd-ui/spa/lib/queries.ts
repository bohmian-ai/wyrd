/**
 * Shared TanStack Query keys, options, invalidation prefixes, and Account
 * credential mutations. Route loaders and components share these exact option
 * objects so preloads and re-renders never trigger duplicate requests.
 */
import { infiniteQueryOptions, queryOptions, type QueryClient } from '@tanstack/react-query';
import type {
  AccessCounts,
  AccessSummary,
  AnalyticsAsset,
  AnalyticsAssetKind,
  AnalyticsAssetList,
  AnalyticsExecution,
  AnalyticsHome,
  ArtifactInventoryResponse,
  BifrostTableDescription,
  BifrostTableEntry,
  BrowserSessionView,
  CardFilePreview,
  CardInventoryResponse,
  CardRef,
  CompareRunsResponse,
  CreateUserCredentialRequest,
  CredentialListResponse,
  CurrentUserProfile,
  DashboardDefinition,
  DashboardExecution,
  DestinationDeliveryDetail,
  DestinationId,
  DestinationPage,
  DestinationView,
  DiscoveryPage,
  ExecuteAnalyticsRequest,
  ExecuteDashboardDefinitionRequest,
  ExecutionDriftHistoryResponse,
  ExecutionDriftQuery,
  ExecutionGroupMemberPage,
  ExecutionGroupMembersQuery,
  ExecutionInputSlotResponse,
  ExecutionInspectionQuery,
  ExecutionPageQuery,
  ExecutionPublicationTextResponse,
  ExecutionReviewAssociationResponse,
  ExecutionSelections,
  FindingFeedbackPage,
  FindingFeedbackQuery,
  GatewayUsageModelsRequest,
  GatewayUsageSummaryRequest,
  GatewayViewQuery,
  GetCardResponse,
  GithubConnectionView,
  HardwareSamplePage,
  HomeServicesRequest,
  HomeServicesResponse,
  HumanConnectionsResponse,
  InvocationPage,
  IssuedCredential,
  LatestDeliveriesResponse,
  ListAnalyticsAssetsQuery,
  ListCardsRequest,
  ListCardsResponse,
  ListRepositoriesRequest,
  ListRepositoriesResponse,
  LoginMethodsResponse,
  LoginPolicyView,
  ObserveAttributeKeysRequest,
  ObserveAttributeKeysResponse,
  ObserveFilter,
  ObserveLogDetailRequest,
  ObserveLogDetailResponse,
  ObserveLogsSearchRequest,
  ObserveLogsSearchResponse,
  ObserveLogsTimelineRequest,
  ObserveLogsTimelineResponse,
  ObserveMetricGroupKeysRequest,
  ObserveMetricGroupKeysResponse,
  ObserveMetricNamesRequest,
  ObserveMetricNamesResponse,
  ObserveMetricPointsRequest,
  ObserveMetricPointsResponse,
  ObserveMetricSeriesRequest,
  ObserveMetricSeriesResponse,
  ObserveOverviewSectionRequest,
  ObserveOverviewSectionResponse,
  ObserveOverviewSelectorsRequest,
  ObserveOverviewSelectorsResponse,
  ObserveSignalKind,
  ObserveSpansSearchRequest,
  ObserveSpansSearchResponse,
  ObserveTracesSearchRequest,
  ObserveTracesSearchResponse,
  ObserveTracesSummaryRequest,
  ObserveTracesSummaryResponse,
  OperatorConnectionPage,
  PanelChart,
  PermissionCatalog,
  PrincipalPage,
  PrincipalQuery,
  ProviderCredentialInventory,
  Publication,
  PublicationPage,
  PublicationSelector,
  PullRequestReviewMembersRequest,
  PullRequestReviewMembersResponse,
  RelatedCardsRequest,
  RelatedCardsResponse,
  ResolvedShortLink,
  RoleList,
  RoleQuery,
  RumExplorer,
  RumExplorerQuery,
  RunFilePage,
  RunFilesQuery,
  RunQuery,
  RunRecord,
  RunSummaryPage,
  RunTable,
  RunTablePage,
  RunTablePreview,
  SearchDeliveriesRequest,
  SearchDestinationReferencesResponse,
  SearchDestinationTestsRequest,
  SearchPullRequestReviewsRequest,
  SearchPullRequestReviewsResponse,
  SignupProofResponse,
  TableExpirationList,
  TenantDefaultRetention,
  TraceSpanDetailResponse,
  TraceSpansPageResponse,
  TrustedIssuerPage,
  StoredObjectPage,
  SubscriptionStatus,
  WorkspaceDeletionStatus,
  UsageQuery,
  UsageReport,
  UsageSummary,
  UserInvitationList,
  VerificationDetails,
  VerificationExecutionState,
  VerifyFacetField,
  VerifyFilter,
  VerifySearchRequest,
  VerifySearchResponse,
  VerifySummaryRequest,
  VerifySummaryResponse,
  WyrdProblem,
} from '@spa/generated/contracts';
import {
  deleteUserCredential,
  describeBifrostTable,
  getAccessCounts,
  getAnalyticsAsset,
  getAnalyticsHome,
  getBrowserSessions,
  getCardByRef,
  getCardByUid,
  listCardFiles,
  listCards,
  postCardFilePreview,
  postCompareRuns,
  postRelatedCards,
  postRunHardware,
  postRunSearch,
  postRunTablePreview,
  postRunTables,
  getCardInventory,
  getCurrentUserProfile,
  getDefaultRetention,
  getDelivery,
  getExecutionDetails,
  getExecutionDrift,
  getExecutionFeedback,
  getExecutionGroupMembers,
  getExecutionInputSlot,
  getExecutionInvocations,
  getExecutionPublication,
  getExecutionPublications,
  getExecutionPublicationText,
  getExecutionReview,
  getExecutionState,
  getDestination,
  getGatewayControlsView,
  getGatewayDeploymentsView,
  getGatewayOverviewView,
  getGatewayPricingView,
  getGithubConnection,
  getHumanConnections,
  getLoginMethods,
  getLoginPolicy,
  getPermissionCatalog,
  getPrincipalAccess,
  getPrincipalChoices,
  getRumExplorer,
  getRun,
  getRunFiles,
  getShortLink,
  getTraceSpanDetail,
  getSubscription,
  getWorkspaceDeletion,
  getUsage,
  getUsageSummary,
  listAnalyticsAssets,
  listBifrostTables,
  listDestinations,
  listInvitations,
  listOperatorConnections,
  listPrincipalCredentials,
  listPrincipals,
  listProviderCredentials,
  listStoredObjects,
  listRepositories,
  listRoles,
  listTableExpirations,
  listTrustedIssuers,
  postCreateUserCredential,
  postDeliverySearch,
  postDestinationReferenceSearch,
  postDestinationTestSearch,
  postExecuteAnalytics,
  postExecuteDashboard,
  postExecuteDashboardDefinition,
  postGatewayUsageModels,
  postGatewayUsageSummary,
  postHomeServices,
  postLatestDeliveries,
  postObserveAttributeKeys,
  postObserveValues,
  postObserveLogDetail,
  postObserveLogsSearch,
  postObserveLogsTimeline,
  postObserveMetricGroupKeys,
  postObserveMetricNames,
  postObserveMetricPoints,
  postObserveMetricSeries,
  postObserveOverviewSection,
  postObserveOverviewSelectors,
  postObserveSpansSearch,
  postObserveTracesSearch,
  postObserveTracesSummary,
  postReviewMembers,
  postReviewSearch,
  postTraceSpansPage,
  postVerifySearch,
  postVerifySummary,
  postVerifyValues,
} from './http';
import { fetchDiscoveryPage, fetchSignupProof } from './onboarding';
import { classifyHttpError, localFailureDisplay, SpaHttpError } from './problems';
import type { ExactCard } from './investigation';
import { CACHE_TIERS } from './query';

/** Highlight context a trace view carries from the search it was opened from. */
export interface TraceSpansParams {
  readonly highlight_from?: string;
  readonly highlight_to?: string;
  readonly highlight_filters?: ObserveFilter;
}

const TRACE_SPANS_PAGE_LIMIT = 10_000;

/** One facet field's population. Pass the complete committed `filters`; the key drops the field's own selection. */
export type FacetKeyInput = {
  readonly domain: 'verify' | 'observe';
  readonly signal?: ObserveSignalKind;
  readonly field: string;
  readonly from: string;
  readonly to: string;
  readonly filters: VerifyFilter | ObserveFilter;
  readonly search: string;
  readonly limit: number;
  readonly cursor: string | null;
};

/** A facet input reduced to what decides its values. */
type FacetPopulationKey = Omit<FacetKeyInput, 'filters'> & {
  readonly filters: Readonly<Record<string, unknown>>;
};

/** One facet field's counted values, common to Verify and Observe. */
export interface FacetSection {
  readonly field: string;
  readonly values: readonly {
    readonly value: string;
    readonly count: number;
    readonly label?: string | null;
  }[];
  readonly next_cursor?: string | null;
}

/** The access reads a change can make stale, each invalidated on its own. */
export type AccessRead = 'accounts' | 'grants' | 'keys' | 'roles' | 'counts' | 'invitations';

/** The owners whose stored secrets are listed one page at a time. */
export type PagedSecretOwner = 'provider' | 'operator' | 'issuer';

/** Everything that decides a dashboard's results. Layout, titles and descriptions never do. */
export interface DashboardRunIdentity {
  readonly dashboardId: string;
  readonly panels: readonly { readonly id: string; readonly chart: PanelChart }[];
  readonly variables: DashboardDefinition['variables'];
  readonly selections: ExecutionSelections;
  readonly variableText: Readonly<Record<string, string>>;
}

/** Order panels by id and drop anything beyond the declared identity, so equivalent runs share one key. */
function canonicalizeRunIdentity(run: DashboardRunIdentity): DashboardRunIdentity {
  return {
    dashboardId: run.dashboardId,
    panels: run.panels
      .map(({ id, chart }) => ({ id, chart }))
      .sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)),
    variables: run.variables ?? [],
    selections: run.selections,
    variableText: run.variableText,
  };
}

/** Normalized query keys and invalidation prefixes: always scoped by tenant, viewer (when known), operation, and normalized inputs. */
export const queryKeys = {
  session: (tenantKey: string) => ['session', tenantKey] as const,
  sessionList: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'session-list'] as const,
  methods: (tenantKey: string | null) => ['methods', tenantKey ?? '__root__'] as const,
  signupProof: () => ['signup', 'proof'] as const,
  discoveryPage: (cursor: string) => ['workspaces', 'discovery', cursor] as const,
  profile: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'profile'] as const,
  credentialsPrefix: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'credentials'] as const,
  credentials: (tenantKey: string, viewerId: string, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'credentials', after ?? ''] as const,
  // Workspace security settings
  humanConnections: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'identity', 'connections'] as const,
  loginPolicy: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'identity', 'login-policy'] as const,
  /** Every cached page of one stored-secret owner. */
  secretsPrefix: (tenantKey: string, viewerId: string, owner: PagedSecretOwner) =>
    ['tenant', tenantKey, viewerId, 'secrets', owner] as const,
  secrets: (tenantKey: string, viewerId: string, owner: PagedSecretOwner, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'secrets', owner, after ?? ''] as const,
  providerCredential: (tenantKey: string, viewerId: string, name: string) =>
    ['tenant', tenantKey, viewerId, 'secrets', 'provider', { name }] as const,
  /** Every cached destination page and detail. */
  destinationsPrefix: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'destinations'] as const,
  destinations: (tenantKey: string, viewerId: string, after: string | null) =>
    ['tenant', tenantKey, viewerId, 'destinations', 'page', after ?? ''] as const,
  destination: (tenantKey: string, viewerId: string, id: string) =>
    ['tenant', tenantKey, viewerId, 'destinations', 'one', id] as const,
  destinationReferences: (tenantKey: string, viewerId: string, id: string) =>
    ['tenant', tenantKey, viewerId, 'destinations', 'references', id] as const,
  /** What was sent through destinations: latest outcomes, history pages, one delivery, or test sends. */
  deliveries: (tenantKey: string, viewerId: string, read: 'latest' | 'history' | 'one' | 'tests', selection: unknown) =>
    ['tenant', tenantKey, viewerId, 'deliveries', read, selection] as const,
  /** Every cached page of test sends. */
  testSendsPrefix: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'deliveries', 'tests'] as const,
  /** Every cached page of table expirations. */
  tableExpirationsPrefix: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'expiration', 'tables'] as const,
  tableExpirations: (tenantKey: string, viewerId: string, cursor: string | null) =>
    ['tenant', tenantKey, viewerId, 'expiration', 'tables', cursor ?? ''] as const,
  defaultRetention: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'expiration', 'default'] as const,
  // Access
  permissionCatalog: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'permission-catalog'] as const,
  /** Every cached answer of one access read. */
  access: (tenantKey: string, viewerId: string, read: AccessRead) => ['tenant', tenantKey, viewerId, 'access', read] as const,
  // Verify & Execution
  verifySearch: (tenantKey: string, viewerId: string, req: VerifySearchRequest) =>
    ['tenant', tenantKey, viewerId, 'verify', 'search', req] as const,
  verifySummary: (tenantKey: string, viewerId: string, req: VerifySummaryRequest) =>
    ['tenant', tenantKey, viewerId, 'verify', 'summary', req] as const,
  reviewSearch: (tenantKey: string, viewerId: string, req: SearchPullRequestReviewsRequest) =>
    ['tenant', tenantKey, viewerId, 'reviews', 'search', req] as const,
  reviewMembers: (tenantKey: string, viewerId: string, req: PullRequestReviewMembersRequest) =>
    ['tenant', tenantKey, viewerId, 'reviews', 'members', req] as const,
  githubConnection: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'integrations', 'github'] as const,
  /** Every cached repository list; connecting GitHub or declaring a Card changes them all. */
  repositoriesPrefix: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'repositories'] as const,
  repositories: (tenantKey: string, viewerId: string, query: ListRepositoriesRequest) =>
    ['tenant', tenantKey, viewerId, 'repositories', query] as const,
  executionState: (tenantKey: string, viewerId: string, executionId: string, resultId: string | null) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'state', resultId ?? ''] as const,
  executionDetails: (tenantKey: string, viewerId: string, executionId: string, resultId: string | null) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'details', resultId ?? ''] as const,
  executionInvocations: (tenantKey: string, viewerId: string, executionId: string, query: ExecutionPageQuery) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'invocations', query] as const,
  executionPublications: (tenantKey: string, viewerId: string, executionId: string, query: ExecutionPageQuery) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'publications', query] as const,
  executionPublication: (
    tenantKey: string,
    viewerId: string,
    executionId: string,
    stepId: string,
    name: string,
    selector: PublicationSelector,
  ) => ['tenant', tenantKey, viewerId, 'execution', executionId, 'publication', stepId, name, selector] as const,
  executionFeedback: (
    tenantKey: string,
    viewerId: string,
    executionId: string,
    resultId: string | null,
    query: FindingFeedbackQuery,
  ) => ['tenant', tenantKey, viewerId, 'execution', executionId, 'feedback', resultId ?? '', query] as const,
  /** Every cached page of feedback on one execution's report. */
  executionFeedbackPrefix: (tenantKey: string, viewerId: string, executionId: string) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'feedback'] as const,
  executionInputSlot: (tenantKey: string, viewerId: string, executionId: string, slot: string) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'input', slot] as const,
  executionGroupMembers: (tenantKey: string, viewerId: string, executionId: string, query: ExecutionGroupMembersQuery) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'group-members', query] as const,
  executionDrift: (tenantKey: string, viewerId: string, executionId: string, query: ExecutionDriftQuery) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'drift', query] as const,
  executionReview: (tenantKey: string, viewerId: string, executionId: string) =>
    ['tenant', tenantKey, viewerId, 'execution', executionId, 'review'] as const,
  executionPublicationText: (
    tenantKey: string,
    viewerId: string,
    executionId: string,
    stepId: string,
    name: string,
    query: PublicationSelector,
  ) => ['tenant', tenantKey, viewerId, 'execution', executionId, 'pub-text', stepId, name, query] as const,
  facet: (tenantKey: string, viewerId: string, normalizedInput: FacetPopulationKey) =>
    ['tenant', tenantKey, viewerId, 'facet', normalizedInput] as const,
  // Observe & Trace
  observeOverviewSection: (tenantKey: string, viewerId: string, req: ObserveOverviewSectionRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'overview', req.section, req] as const,
  observeOverviewSelectors: (tenantKey: string, viewerId: string, req: ObserveOverviewSelectorsRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'overview', 'selectors', req] as const,
  observeLogsSearch: (tenantKey: string, viewerId: string, req: ObserveLogsSearchRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'logs', 'search', req] as const,
  observeLogsTimeline: (tenantKey: string, viewerId: string, req: ObserveLogsTimelineRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'logs', 'timeline', req] as const,
  observeLogDetail: (tenantKey: string, viewerId: string, req: ObserveLogDetailRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'logs', 'detail', req] as const,
  observeTracesSearch: (tenantKey: string, viewerId: string, req: ObserveTracesSearchRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'traces', 'search', req] as const,
  observeSpansSearch: (tenantKey: string, viewerId: string, req: ObserveSpansSearchRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'spans', 'search', req] as const,
  observeTracesSummary: (tenantKey: string, viewerId: string, req: ObserveTracesSummaryRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'traces', 'summary', req] as const,
  observeAttributeKeys: (tenantKey: string, viewerId: string, req: ObserveAttributeKeysRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'attributes', req] as const,
  observeMetricNames: (tenantKey: string, viewerId: string, req: ObserveMetricNamesRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'metrics', 'names', req] as const,
  observeMetricPoints: (tenantKey: string, viewerId: string, req: ObserveMetricPointsRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'metrics', 'points', req] as const,
  observeMetricSeries: (tenantKey: string, viewerId: string, req: ObserveMetricSeriesRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'metrics', 'series', req] as const,
  observeMetricGroupKeys: (tenantKey: string, viewerId: string, req: ObserveMetricGroupKeysRequest) =>
    ['tenant', tenantKey, viewerId, 'observe', 'metrics', 'group-keys', req] as const,
  traceSpans: (tenantKey: string, viewerId: string, traceId: string, params: TraceSpansParams) =>
    [
      'tenant',
      tenantKey,
      viewerId,
      'trace',
      traceId,
      'spans',
      {
        limit: TRACE_SPANS_PAGE_LIMIT,
        highlight_from: params.highlight_from ?? null,
        highlight_to: params.highlight_to ?? null,
        highlight_filters: params.highlight_filters ?? {},
      },
    ] as const,
  traceSpanDetail: (tenantKey: string, viewerId: string, traceId: string, spanId: string) =>
    ['tenant', tenantKey, viewerId, 'trace', traceId, 'span', spanId] as const,
  rumExplorer: (tenantKey: string, viewerId: string, query: RumExplorerQuery) =>
    ['tenant', tenantKey, viewerId, 'rum', 'explorer', query] as const,
  // Gateway administration
  /** Every recorded-usage read, so a refresh of an unchanged window can ask for all of them again. */
  gatewayUsagePrefix: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'gateway', 'usage'] as const,
  gatewayUsageSummary: (tenantKey: string, viewerId: string, req: GatewayUsageSummaryRequest) =>
    ['tenant', tenantKey, viewerId, 'gateway', 'usage', req.section, req] as const,
  gatewayUsageModels: (tenantKey: string, viewerId: string, req: GatewayUsageModelsRequest) =>
    ['tenant', tenantKey, viewerId, 'gateway', 'usage', 'models', req] as const,
  gatewayView: (tenantKey: string, viewerId: string, view: 'overview' | 'deployments' | 'controls') =>
    ['tenant', tenantKey, viewerId, 'gateway', 'view', view] as const,
  gatewayPricingPrefix: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'gateway', 'view', 'pricing'] as const,
  gatewayPricing: (tenantKey: string, viewerId: string, query: GatewayViewQuery) =>
    ['tenant', tenantKey, viewerId, 'gateway', 'view', 'pricing', query] as const,
  principalNames: (tenantKey: string, viewerId: string, ids: readonly string[]) =>
    ['tenant', tenantKey, viewerId, 'principals', 'names', ids] as const,
  // Home, Analytics, Dashboards, Bifrost, Cards, Short Links
  /** Every cached month of one workspace's usage. */
  usagePrefix: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'usage'] as const,
  storedObjects: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'storage', 'objects'] as const,
  subscription: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'subscription'] as const,
  deletion: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'deletion'] as const,
  usage: (tenantKey: string, viewerId: string, query: UsageQuery) => ['tenant', tenantKey, viewerId, 'usage', query] as const,
  usageSummary: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'usage', 'summary'] as const,
  homeSelection: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'home', 'selection'] as const,
  homeServices: (tenantKey: string, viewerId: string, req: HomeServicesRequest) =>
    ['tenant', tenantKey, viewerId, 'home', 'services', req] as const,
  cardInventory: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'cards', 'inventory'] as const,
  cardByUid: (tenantKey: string, viewerId: string, kind: string, cardUid: string) =>
    ['tenant', tenantKey, viewerId, 'cards', 'by-uid', kind, cardUid] as const,
  cardByRef: (tenantKey: string, viewerId: string, kind: string, name: string, version: string) =>
    ['tenant', tenantKey, viewerId, 'cards', 'by-ref', kind, name, version] as const,
  cardList: (tenantKey: string, viewerId: string, query: ListCardsRequest) =>
    ['tenant', tenantKey, viewerId, 'cards', 'list', query] as const,
  relatedCards: (tenantKey: string, viewerId: string, request: RelatedCardsRequest) =>
    ['tenant', tenantKey, viewerId, 'cards', 'related', request] as const,
  cardFiles: (tenantKey: string, viewerId: string, cardUid: string) =>
    ['tenant', tenantKey, viewerId, 'cards', 'files', cardUid] as const,
  cardFilePreview: (tenantKey: string, viewerId: string, cardUid: string, path: string) =>
    ['tenant', tenantKey, viewerId, 'cards', 'preview', cardUid, path] as const,
  /** Every read of recorded Runs, which a refresh takes again together. */
  runs: (tenantKey: string, viewerId: string) => ['tenant', tenantKey, viewerId, 'runs'] as const,
  runList: (tenantKey: string, viewerId: string, query: RunQuery) =>
    ['tenant', tenantKey, viewerId, 'runs', 'list', query] as const,
  run: (tenantKey: string, viewerId: string, runId: string) => ['tenant', tenantKey, viewerId, 'runs', 'one', runId] as const,
  runComparison: (tenantKey: string, viewerId: string, experimentUid: string, runIds: readonly string[]) =>
    ['tenant', tenantKey, viewerId, 'runs', 'comparison', experimentUid, runIds] as const,
  runMetric: (tenantKey: string, viewerId: string, runId: string, name: string) =>
    ['tenant', tenantKey, viewerId, 'runs', 'metric', runId, name] as const,
  runFiles: (tenantKey: string, viewerId: string, runId: string, query: RunFilesQuery) =>
    ['tenant', tenantKey, viewerId, 'runs', 'files', runId, query] as const,
  runTables: (tenantKey: string, viewerId: string, runId: string, path: string | null) =>
    ['tenant', tenantKey, viewerId, 'runs', 'tables', runId, path] as const,
  runTablePreview: (tenantKey: string, viewerId: string, runId: string, path: string, tableUid: string) =>
    ['tenant', tenantKey, viewerId, 'runs', 'table-preview', runId, path, tableUid] as const,
  runHardware: (tenantKey: string, viewerId: string, runId: string) =>
    ['tenant', tenantKey, viewerId, 'runs', 'hardware', runId] as const,
  analyticsAssetsPrefix: (tenantKey: string, viewerId: string) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'assets'] as const,
  analyticsAssets: (tenantKey: string, viewerId: string, kind: AnalyticsAssetKind | 'all', cursor: string | null) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'assets', kind, cursor ?? ''] as const,
  /** Every cached revision of one asset, its latest included. */
  analyticsAssetPrefix: (tenantKey: string, viewerId: string, id: string) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'asset', id] as const,
  analyticsAsset: (tenantKey: string, viewerId: string, id: string, revision: number | null = null) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'asset', id, revision ?? 'latest'] as const,
  analyticsRun: (tenantKey: string, viewerId: string, runId: number, req: ExecuteAnalyticsRequest) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'run', runId, req] as const,
  /** Every cached run of one saved dashboard. */
  dashboardExecPrefix: (tenantKey: string, viewerId: string, dashboardId: string) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'dashboard-exec', { dashboardId }] as const,
  dashboardExec: (tenantKey: string, viewerId: string, runIdentity: DashboardRunIdentity) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'dashboard-exec', canonicalizeRunIdentity(runIdentity)] as const,
  dashboardDefinitionExecution: (tenantKey: string, viewerId: string, req: ExecuteDashboardDefinitionRequest) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'dashboard-def-exec', req] as const,
  /** Under the assets prefix, so publishing a saved asset refreshes the library too. */
  analyticsLibrary: (tenantKey: string, viewerId: string, query: ListAnalyticsAssetsQuery) =>
    ['tenant', tenantKey, viewerId, 'analytics', 'assets', 'library', query] as const,
  bifrostTables: (tenantKey: string, viewerId: string, prefix: string) =>
    ['tenant', tenantKey, viewerId, 'bifrost', 'tables', prefix] as const,
  bifrostTableDescription: (tenantKey: string, viewerId: string, namespace: string, name: string) =>
    ['tenant', tenantKey, viewerId, 'bifrost', 'table', namespace, name] as const,
  shortLink: (tenantKey: string, viewerId: string, linkId: string) =>
    ['tenant', tenantKey, viewerId, 'short-link', linkId] as const,
};

/** Selected workspace session (`GET /auth/browser/session?tenant=<key>`). */
export function selectedSessionQueryOptions(tenantKey: string) {
  return queryOptions({
    queryKey: queryKeys.session(tenantKey),
    queryFn: async ({ signal }): Promise<BrowserSessionView | null> => {
      const result = await getBrowserSessions({ tenant: tenantKey }, signal);
      return result.sessions.find((session) => session.tenant === tenantKey) ?? null;
    },
    staleTime: 0,
    // Keep the loader's in-flight/just-settled promise alive until TenantLayout mounts,
    // without retaining stale sessions across identity resets (which discard the QueryClient).
    gcTime: 5_000,
  });
}

/** Advertised authentication methods (`GET /auth/browser/methods[?tenant=<key>]`). */
export function methodsQueryOptions(tenantKey: string | null) {
  return queryOptions({
    queryKey: queryKeys.methods(tenantKey),
    queryFn: ({ signal }): Promise<LoginMethodsResponse> =>
      getLoginMethods(tenantKey === null ? {} : { tenant: tenantKey }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Live signup proof metadata (`GET /auth/signup/proof`) with cancellation and transient retry. */
export function signupProofQueryOptions() {
  return queryOptions({
    queryKey: queryKeys.signupProof(),
    queryFn: ({ signal }): Promise<SignupProofResponse> => fetchSignupProof(signal),
    staleTime: 0,
    gcTime: 0,
  });
}

/** Next page of workspace discovery (`GET /auth/browser/workspaces?cursor=...`) with cancellation and bounded retries. */
export function discoveryPageQueryOptions(cursor: string) {
  return queryOptions({
    queryKey: queryKeys.discoveryPage(cursor),
    queryFn: ({ signal }): Promise<DiscoveryPage> => fetchDiscoveryPage(cursor, signal),
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: 300_000,
  });
}

/** Authenticated viewer's profile (`GET /v1/tenants/{tenantKey}/principals/me`). Shared by shell and Account. */
export function profileQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.profile(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<CurrentUserProfile> => getCurrentUserProfile(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One page of the viewer's own personal API keys (`GET /v1/tenants/{tenantKey}/principals/{viewerId}/credentials`). */
export function credentialsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.credentials(tenantKey, viewerId, after),
    queryFn: ({ signal }): Promise<CredentialListResponse> =>
      listPrincipalCredentials(
        tenantKey,
        viewerId,
        after ? { limit: 50, cursor: after } : { limit: 50 },
        signal,
      ),
    ...CACHE_TIERS.settings,
  });
}

/** Live session enumeration for Account's workspace switcher (`GET /auth/browser/session`). */
export function sessionListQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.sessionList(tenantKey, viewerId),
    queryFn: async ({ signal }): Promise<readonly BrowserSessionView[]> => {
      const result = await getBrowserSessions({}, signal);
      return result.sessions;
    },
    ...CACHE_TIERS.settings,
  });
}

/** Invalidate only the specified viewer's personal credential pages without touching profile, sessions, or other viewers. */
export function invalidateViewerCredentials(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
): Promise<void> {
  return queryClient.invalidateQueries({
    queryKey: queryKeys.credentialsPrefix(tenantKey, viewerId),
  });
}

/** Issue a personal API key through the single HTTP owner and invalidate only that viewer's credential pages. */
export async function issueViewerCredential(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
  body: CreateUserCredentialRequest,
): Promise<IssuedCredential> {
  const issued = await postCreateUserCredential(tenantKey, viewerId, body);
  await invalidateViewerCredentials(queryClient, tenantKey, viewerId);
  return issued;
}

/** Revoke a personal API key through the single HTTP owner and invalidate only that viewer's credential pages. */
export async function revokeViewerCredential(
  queryClient: QueryClient,
  tenantKey: string,
  viewerId: string,
  credentialId: string,
): Promise<void> {
  await deleteUserCredential(tenantKey, viewerId, credentialId);
  await invalidateViewerCredentials(queryClient, tenantKey, viewerId);
}

/* ── Workspace security settings ───────────────────────────────────────── */

/** Rows one page of notification connections or trusted issuers lists. */
const SECRET_PAGE_LIMIT = 100;

/** The workspace's Active and Candidate company connections, redacted. */
export function humanConnectionsQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.humanConnections(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<HumanConnectionsResponse> => getHumanConnections(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Whether company SSO is required, and how many people requiring it would lock out. */
export function loginPolicyQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.loginPolicy(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<LoginPolicyView> => getLoginPolicy(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Reread how people sign in: the connections, the policy bound to them, and the methods the login page offers. */
export async function invalidateSignIn(queryClient: QueryClient, tenantKey: string, viewerId: string): Promise<void> {
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: queryKeys.humanConnections(tenantKey, viewerId) }),
    queryClient.invalidateQueries({ queryKey: queryKeys.loginPolicy(tenantKey, viewerId) }),
    queryClient.invalidateQueries({ queryKey: queryKeys.methods(tenantKey) }),
  ]);
}

/** One page of Gateway provider keys, each with the deployments that use it. */
export function providerCredentialsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.secrets(tenantKey, viewerId, 'provider', after),
    queryFn: ({ signal }): Promise<ProviderCredentialInventory> => listProviderCredentials(tenantKey, { after }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One Gateway provider key by name, for a link to a key beyond the listed page. */
export function providerCredentialQueryOptions(tenantKey: string, viewerId: string, name: string) {
  return queryOptions({
    queryKey: queryKeys.providerCredential(tenantKey, viewerId, name),
    queryFn: ({ signal }): Promise<ProviderCredentialInventory> => listProviderCredentials(tenantKey, { name }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One page of notification connections. */
export function operatorConnectionsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.secrets(tenantKey, viewerId, 'operator', after),
    queryFn: ({ signal }): Promise<OperatorConnectionPage> =>
      listOperatorConnections(tenantKey, { limit: SECRET_PAGE_LIMIT, after }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Rows one page of notification destinations lists. */
const DESTINATION_PAGE_LIMIT = 50;

/** One page of notification destinations, each with its whole configuration. */
export function destinationsQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.destinations(tenantKey, viewerId, after),
    queryFn: ({ signal }): Promise<DestinationPage> => listDestinations(tenantKey, { limit: DESTINATION_PAGE_LIMIT, after }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One notification destination, for a link to one beyond the listed page. */
export function destinationQueryOptions(tenantKey: string, viewerId: string, id: string) {
  return queryOptions({
    queryKey: queryKeys.destination(tenantKey, viewerId, id),
    queryFn: ({ signal }): Promise<DestinationView> => getDestination(tenantKey, id, signal),
    ...CACHE_TIERS.settings,
  });
}

/** The Card versions whose bindings send to one destination, newest first, one server page at a time. */
export function destinationReferencesQueryOptions(tenantKey: string, viewerId: string, id: DestinationId) {
  return infiniteQueryOptions({
    queryKey: queryKeys.destinationReferences(tenantKey, viewerId, id),
    queryFn: ({ pageParam, signal }): Promise<SearchDestinationReferencesResponse> =>
      postDestinationReferenceSearch(tenantKey, { destination_id: id, cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.progress,
  });
}

/** Days of notification history read unless a viewer chooses otherwise. */
export const DELIVERY_DAYS = 30;

/** The last `days` days, as a history read selects them. */
function lastDays(days: number): { from: string; to: string } {
  const now = Date.now();
  return { from: new Date(now - days * 86_400_000).toISOString(), to: new Date(now).toISOString() };
}

/** Continues a history page within the range its first page read. */
type HistoryPosition = { readonly from: string; readonly to: string; readonly cursor: string } | undefined;

/** The newest outcome of each of `destinations`, in one read. */
export function latestDeliveriesQueryOptions(tenantKey: string, viewerId: string, destinations: readonly DestinationId[]) {
  return queryOptions({
    queryKey: queryKeys.deliveries(tenantKey, viewerId, 'latest', destinations),
    queryFn: ({ signal }): Promise<LatestDeliveriesResponse> =>
      postLatestDeliveries(tenantKey, { destination_ids: destinations, ...lastDays(DELIVERY_DAYS) }, signal),
    enabled: destinations.length > 0,
    ...CACHE_TIERS.progress,
  });
}

/** Dispatches at their latest outcome, newest first, one server page at a time. */
export function deliveryHistoryQueryOptions(
  tenantKey: string,
  viewerId: string,
  { days, ...selection }: Pick<SearchDeliveriesRequest, 'destination_id' | 'outcome'> & { readonly days: number },
) {
  return infiniteQueryOptions({
    queryKey: queryKeys.deliveries(tenantKey, viewerId, 'history', { days, ...selection }),
    queryFn: async ({ pageParam, signal }) => {
      const range = pageParam ?? lastDays(days);
      return { ...(await postDeliverySearch(tenantKey, { ...selection, ...range }, signal)), from: range.from, to: range.to };
    },
    initialPageParam: undefined as HistoryPosition,
    getNextPageParam: ({ next_cursor: cursor, from, to }): HistoryPosition => (cursor ? { from, to, cursor } : undefined),
    ...CACHE_TIERS.progress,
  });
}

/** One dispatch's attempts and the other reactions of its execution. */
export function deliveryQueryOptions(tenantKey: string, viewerId: string, id: string) {
  return queryOptions({
    queryKey: queryKeys.deliveries(tenantKey, viewerId, 'one', id),
    queryFn: ({ signal }): Promise<DestinationDeliveryDetail> => getDelivery(tenantKey, id, signal),
    ...CACHE_TIERS.progress,
  });
}

/** Recorded test sends, newest first, one server page at a time. */
export function destinationTestsQueryOptions(
  tenantKey: string,
  viewerId: string,
  { days, ...selection }: Pick<SearchDestinationTestsRequest, 'destination_id'> & { readonly days: number },
) {
  return infiniteQueryOptions({
    queryKey: queryKeys.deliveries(tenantKey, viewerId, 'tests', { days, ...selection }),
    queryFn: async ({ pageParam, signal }) => {
      const range = pageParam ?? lastDays(days);
      return { ...(await postDestinationTestSearch(tenantKey, { ...selection, ...range }, signal)), from: range.from, to: range.to };
    },
    initialPageParam: undefined as HistoryPosition,
    getNextPageParam: ({ next_cursor: cursor, from, to }): HistoryPosition => (cursor ? { from, to, cursor } : undefined),
    ...CACHE_TIERS.progress,
  });
}

/** One page of the trusted issuers that hold a client secret. */
export function trustedIssuersQueryOptions(tenantKey: string, viewerId: string, after: string | null) {
  return queryOptions({
    queryKey: queryKeys.secrets(tenantKey, viewerId, 'issuer', after),
    queryFn: ({ signal }): Promise<TrustedIssuerPage> =>
      listTrustedIssuers(tenantKey, { secret_only: true, limit: SECRET_PAGE_LIMIT, after }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One server-bounded page of the tables whose data may expire. */
export function tableExpirationsQueryOptions(tenantKey: string, viewerId: string, cursor: string | null) {
  return queryOptions({
    queryKey: queryKeys.tableExpirations(tenantKey, viewerId, cursor),
    queryFn: ({ signal }): Promise<TableExpirationList> => listTableExpirations(tenantKey, { cursor }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** The workspace's default retention. */
export function defaultRetentionQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.defaultRetention(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<TenantDefaultRetention> => getDefaultRetention(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/* ── Access ────────────────────────────────────────────────────────────── */

/** Accounts on one directory page. */
const ACCOUNT_PAGE_LIMIT = 100;

/** The permission vocabulary: read once, then every preview and role edit works from it. */
export function permissionCatalogQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.permissionCatalog(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<PermissionCatalog> => getPermissionCatalog(tenantKey, signal),
    ...CACHE_TIERS.immutable,
  });
}

/** One page of people or Service accounts, with counts over the whole filter. */
export function principalsQueryOptions(tenantKey: string, viewerId: string, query: Omit<PrincipalQuery, 'limit'>) {
  return queryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'accounts'), query] as const,
    queryFn: ({ signal }): Promise<PrincipalPage> => listPrincipals(tenantKey, { ...query, limit: ACCOUNT_PAGE_LIMIT }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One account's status and one page of its grants. */
export function principalAccessQueryOptions(tenantKey: string, viewerId: string, principalId: string, after: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'grants'), principalId, after ?? ''] as const,
    queryFn: ({ signal }): Promise<AccessSummary> => getPrincipalAccess(tenantKey, principalId, after, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One page of one account's key metadata. */
export function principalKeysQueryOptions(tenantKey: string, viewerId: string, principalId: string, cursor: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'keys'), principalId, cursor ?? ''] as const,
    queryFn: ({ signal }): Promise<CredentialListResponse> => listPrincipalCredentials(tenantKey, principalId, { limit: 50, cursor }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One page of roles, by name prefix or exact name. */
export function rolesQueryOptions(tenantKey: string, viewerId: string, query: RoleQuery) {
  return queryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'roles'), query] as const,
    queryFn: ({ signal }): Promise<RoleList> => listRoles(tenantKey, query, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Roles to choose from, by name prefix, one server page at a time. */
export function roleChoicesQueryOptions(tenantKey: string, viewerId: string, q?: string) {
  return infiniteQueryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'roles'), 'choices', q ?? null] as const,
    queryFn: ({ pageParam, signal }): Promise<RoleList> => listRoles(tenantKey, { q, after: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

/** People and Service accounts by status, and how many roles there are. */
export function accessCountsQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.access(tenantKey, viewerId, 'counts'),
    queryFn: ({ signal }): Promise<AccessCounts> => getAccessCounts(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Pending invitations and what became of emailing each. */
export function invitationsQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.access(tenantKey, viewerId, 'invitations'),
    queryFn: ({ signal }): Promise<UserInvitationList> => listInvitations(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

/** Reread only what a change to accounts, keys or invitations made stale. */
export async function invalidateAccess(queryClient: QueryClient, tenantKey: string, viewerId: string, reads: readonly AccessRead[]): Promise<void> {
  await Promise.all(reads.map((read) => queryClient.invalidateQueries({ queryKey: queryKeys.access(tenantKey, viewerId, read) })));
}

/**
 * Mark everything this viewer has read stale after their own authority may have
 * changed, so nothing shown outlives the grant it was read under. The
 * permission catalog grants nothing and stays.
 */
export async function invalidateAuthority(queryClient: QueryClient, tenantKey: string, viewerId: string): Promise<void> {
  await queryClient.invalidateQueries({
    queryKey: ['tenant', tenantKey, viewerId],
    predicate: ({ queryKey }) => queryKey[3] !== 'permission-catalog',
  });
}

/* ── Verify & Execution Query Options ──────────────────────────────────── */

export function verifySearchQueryOptions(tenantKey: string, viewerId: string, req: VerifySearchRequest) {
  return queryOptions({
    queryKey: queryKeys.verifySearch(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<VerifySearchResponse> => postVerifySearch(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** Verification results page by page, for a list that keeps the pages already read. */
export function verifySearchPagesQueryOptions(tenantKey: string, viewerId: string, req: Omit<VerifySearchRequest, 'cursor'>) {
  return infiniteQueryOptions({
    queryKey: [...queryKeys.verifySearch(tenantKey, viewerId, req), 'pages'] as const,
    queryFn: ({ pageParam, signal }): Promise<VerifySearchResponse> =>
      postVerifySearch(tenantKey, { ...req, cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.analytical,
  });
}

/** One page of pull request reviews, newest first. */
export function reviewSearchQueryOptions(tenantKey: string, viewerId: string, req: SearchPullRequestReviewsRequest) {
  return queryOptions({
    queryKey: queryKeys.reviewSearch(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<SearchPullRequestReviewsResponse> => postReviewSearch(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** One page of the Verifiers one exact review admitted or refused. */
export function reviewMembersQueryOptions(tenantKey: string, viewerId: string, req: PullRequestReviewMembersRequest) {
  return queryOptions({
    queryKey: queryKeys.reviewMembers(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<PullRequestReviewMembersResponse> => postReviewMembers(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** The workspace's GitHub installation. It changes on GitHub, so it stays fresh only briefly. */
export function githubConnectionQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.githubConnection(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<GithubConnectionView> => getGithubConnection(tenantKey, signal),
    ...CACHE_TIERS.progress,
  });
}

/** Declared and reachable repositories, paged by the server. */
export function repositoriesQueryOptions(tenantKey: string, viewerId: string, query: ListRepositoriesRequest) {
  return infiniteQueryOptions({
    queryKey: queryKeys.repositories(tenantKey, viewerId, query),
    queryFn: ({ pageParam, signal }): Promise<ListRepositoriesResponse> =>
      listRepositories(tenantKey, { ...query, cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.progress,
  });
}

export function verifySummaryQueryOptions(tenantKey: string, viewerId: string, req: VerifySummaryRequest) {
  return queryOptions({
    queryKey: queryKeys.verifySummary(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<VerifySummaryResponse> => postVerifySummary(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

/* ── Facets ────────────────────────────────────────────────────────────── */

const VERIFY_FACET_FILTERS: Readonly<Record<VerifyFacetField, keyof VerifyFilter>> = {
  status: 'statuses',
  verdict: 'verdicts',
  verifier_card_uid: 'verifier_card_uids',
  repository: 'repositories',
  service_name: 'service_names',
  subject_name: 'subject_names',
  run_id: 'run_ids',
  group_id: 'group_ids',
  pull_request: 'pull_requests',
};

const OBSERVE_FACET_FILTERS: Readonly<Record<string, keyof ObserveFilter | undefined>> = {
  service_name: 'services',
  deployment_environment: 'environments',
  severity_text: 'severities',
  status_code: 'statuses',
  name: 'operations',
  kind: 'span_kinds',
  gen_ai_request_model: 'gen_ai_models',
  http_request_method: 'http_methods',
};

/** Distinct fields one facet request may name. */
const MAX_FACET_FIELDS = 9;

function isVerifyFacetField(field: string): field is VerifyFacetField {
  return Object.hasOwn(VERIFY_FACET_FILTERS, field);
}

/** `input` as its cache key: no absent, empty or own-field selections, and multi-values in one order. */
function normalizeFacetInput(input: FacetKeyInput): FacetPopulationKey {
  const own =
    input.domain === 'verify'
      ? isVerifyFacetField(input.field)
        ? VERIFY_FACET_FILTERS[input.field]
        : undefined
      : OBSERVE_FACET_FILTERS[input.field];
  return { ...input, filters: normalizeFilters(input.filters, own) };
}

function normalizeFilters(filters: VerifyFilter | ObserveFilter, omit?: string): Readonly<Record<string, unknown>> {
  const entries: [string, unknown][] = Object.entries(filters);
  return Object.fromEntries(
    entries
      .filter(
        ([name, value]) =>
          name !== omit &&
          value !== undefined &&
          value !== null &&
          value !== '' &&
          !(Array.isArray(value) && value.length === 0),
      )
      .map(([name, value]): [string, unknown] => [
        name,
        Array.isArray(value) ? [...new Set<unknown>(value)].sort() : value,
      ])
      .sort(([a], [b]) => (a < b ? -1 : 1)),
  );
}

function problemError(problem: WyrdProblem): SpaHttpError {
  return new SpaHttpError(problem.status, problem, classifyHttpError(problem.status, problem), problem);
}

function abortedError(): SpaHttpError {
  return new SpaHttpError(0, localFailureDisplay('aborted'), 'aborted');
}

/** Read `fields` of one population; the server omits each field's own selection itself. */
async function readFacets(
  tenantKey: string,
  input: FacetKeyInput,
  fields: readonly string[],
  signal: AbortSignal,
): Promise<readonly (FacetSection & { readonly problem?: WyrdProblem | null })[]> {
  const common = {
    from: input.from,
    to: input.to,
    filters: input.filters,
    limit: input.limit,
    ...(input.search ? { search: input.search } : {}),
    ...(input.cursor !== null ? { cursors: { [input.field]: input.cursor } } : {}),
  };
  if (input.domain === 'verify') {
    return (await postVerifyValues(tenantKey, { ...common, fields: fields.filter(isVerifyFacetField) }, signal))
      .facets;
  }
  if (!input.signal) throw new Error('An Observe facet read names its signal.');
  return (await postObserveValues(tenantKey, { ...common, fields, signal: input.signal }, signal)).facets;
}

/** One field's own section, or that field's own problem. */
function facetSection(
  sections: readonly (FacetSection & { readonly problem?: WyrdProblem | null })[],
  field: string,
): FacetSection {
  const section = sections.find((each) => each.field === field);
  if (!section) throw new SpaHttpError(200, localFailureDisplay('malformed'), 'malformed');
  if (section.problem) throw problemError(section.problem);
  return section;
}

interface FacetConsumer {
  readonly field: string;
  readonly signal: AbortSignal;
  readonly resolve: (section: FacetSection) => void;
  readonly reject: (cause: unknown) => void;
}

/** Facet misses collected until the current microtask checkpoint, by shared population. */
const pendingFacets = new Map<string, FacetConsumer[]>();

/** Send one request for `consumers`; it is aborted only once every one of them has left. */
async function dispatchFacets(
  tenantKey: string,
  input: FacetKeyInput,
  fields: readonly string[],
  consumers: readonly FacetConsumer[],
): Promise<void> {
  const transport = new AbortController();
  let waiting = consumers.length;
  for (const consumer of consumers) {
    consumer.signal.addEventListener(
      'abort',
      () => {
        waiting -= 1;
        if (waiting === 0) transport.abort();
      },
      { once: true },
    );
  }
  try {
    const sections = await readFacets(tenantKey, input, fields, transport.signal);
    for (const consumer of consumers) {
      try {
        consumer.resolve(facetSection(sections, consumer.field));
      } catch (cause) {
        consumer.reject(cause);
      }
    }
  } catch (cause) {
    for (const consumer of consumers) consumer.reject(cause);
  }
}

function batchFacetRead(
  tenantKey: string,
  viewerId: string,
  input: FacetKeyInput,
  signal: AbortSignal,
): Promise<FacetSection> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(abortedError());
      return;
    }
    signal.addEventListener('abort', () => reject(abortedError()), { once: true });
    const population = JSON.stringify([
      tenantKey,
      viewerId,
      input.domain,
      input.signal ?? null,
      input.from,
      input.to,
      normalizeFilters(input.filters),
      input.search,
      input.limit,
    ]);
    const consumer = { field: input.field, signal, resolve, reject };
    const open = pendingFacets.get(population);
    if (open) {
      open.push(consumer);
      return;
    }
    const batch = [consumer];
    pendingFacets.set(population, batch);
    queueMicrotask(() => {
      pendingFacets.delete(population);
      const live = batch.filter((each) => !each.signal.aborted);
      const fields = [...new Set(live.map((each) => each.field))];
      for (let start = 0; start < fields.length; start += MAX_FACET_FIELDS) {
        const slice = fields.slice(start, start + MAX_FACET_FIELDS);
        void dispatchFacets(
          tenantKey,
          input,
          slice,
          live.filter((each) => slice.includes(each.field)),
        );
      }
    });
  });
}

/**
 * One facet field's values, cached on its own. Fields of one population that
 * miss together share a request; a continuation page is always its own request.
 */
export function facetFieldQueryOptions(tenantKey: string, viewerId: string, input: FacetKeyInput) {
  return queryOptions({
    queryKey: queryKeys.facet(tenantKey, viewerId, normalizeFacetInput(input)),
    queryFn: async ({ signal }): Promise<FacetSection> =>
      input.cursor === null
        ? batchFacetRead(tenantKey, viewerId, input, signal)
        : facetSection(await readFacets(tenantKey, input, [input.field], signal), input.field),
    ...CACHE_TIERS.analytical,
  });
}

/** Shared by Home, Verify, and Execution detail so navigating while a read is pending joins one single read. */
export function executionStateQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  resultId: string | null = null,
) {
  const query: ExecutionInspectionQuery = resultId ? { result_id: resultId } : {};
  return queryOptions({
    queryKey: queryKeys.executionState(tenantKey, viewerId, executionId, resultId),
    queryFn: ({ signal }): Promise<VerificationExecutionState> =>
      getExecutionState(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.progress,
  });
}

export function executionDetailsQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  resultId: string | null = null,
) {
  const query: ExecutionInspectionQuery = resultId ? { result_id: resultId } : {};
  return queryOptions({
    queryKey: queryKeys.executionDetails(tenantKey, viewerId, executionId, resultId),
    queryFn: ({ signal }): Promise<VerificationDetails> =>
      getExecutionDetails(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.progress,
  });
}

export function executionInvocationsQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  query: ExecutionPageQuery,
) {
  return queryOptions({
    queryKey: queryKeys.executionInvocations(tenantKey, viewerId, executionId, query),
    queryFn: ({ signal }): Promise<InvocationPage> =>
      getExecutionInvocations(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.progress,
  });
}

export function executionPublicationsQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  query: ExecutionPageQuery,
) {
  return queryOptions({
    queryKey: queryKeys.executionPublications(tenantKey, viewerId, executionId, query),
    queryFn: ({ signal }): Promise<PublicationPage> =>
      getExecutionPublications(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.progress,
  });
}

export function executionPublicationQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  stepId: string,
  name: string,
  selector: PublicationSelector,
) {
  return queryOptions({
    queryKey: queryKeys.executionPublication(tenantKey, viewerId, executionId, stepId, name, selector),
    queryFn: ({ signal }): Promise<Publication> =>
      getExecutionPublication(tenantKey, executionId, stepId, name, selector, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionFeedbackQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  resultId: string | null,
  query: FindingFeedbackQuery,
) {
  return queryOptions({
    queryKey: queryKeys.executionFeedback(tenantKey, viewerId, executionId, resultId, query),
    queryFn: ({ signal }): Promise<FindingFeedbackPage> =>
      getExecutionFeedback(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionInputSlotQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  slot: string,
) {
  return queryOptions({
    queryKey: queryKeys.executionInputSlot(tenantKey, viewerId, executionId, slot),
    queryFn: ({ signal }): Promise<ExecutionInputSlotResponse> =>
      getExecutionInputSlot(tenantKey, executionId, slot, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionGroupMembersQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  query: ExecutionGroupMembersQuery,
) {
  return queryOptions({
    queryKey: queryKeys.executionGroupMembers(tenantKey, viewerId, executionId, query),
    queryFn: ({ signal }): Promise<ExecutionGroupMemberPage> =>
      getExecutionGroupMembers(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionDriftQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  query: ExecutionDriftQuery,
) {
  return queryOptions({
    queryKey: queryKeys.executionDrift(tenantKey, viewerId, executionId, query),
    queryFn: ({ signal }): Promise<ExecutionDriftHistoryResponse> =>
      getExecutionDrift(tenantKey, executionId, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionReviewQueryOptions(tenantKey: string, viewerId: string, executionId: string) {
  return queryOptions({
    queryKey: queryKeys.executionReview(tenantKey, viewerId, executionId),
    queryFn: ({ signal }): Promise<ExecutionReviewAssociationResponse> =>
      getExecutionReview(tenantKey, executionId, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function executionPublicationTextQueryOptions(
  tenantKey: string,
  viewerId: string,
  executionId: string,
  stepId: string,
  name: string,
  query: PublicationSelector,
) {
  return queryOptions({
    queryKey: queryKeys.executionPublicationText(tenantKey, viewerId, executionId, stepId, name, query),
    queryFn: ({ signal }): Promise<ExecutionPublicationTextResponse> =>
      getExecutionPublicationText(tenantKey, executionId, stepId, name, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

/* ── Observe, Trace, and Browser RUM Query Options ─────────────────────── */

export function observeOverviewSectionQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveOverviewSectionRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeOverviewSection(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveOverviewSectionResponse> =>
      postObserveOverviewSection(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeOverviewSelectorsQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveOverviewSelectorsRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeOverviewSelectors(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveOverviewSelectorsResponse> =>
      postObserveOverviewSelectors(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeLogsSearchQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveLogsSearchRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeLogsSearch(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveLogsSearchResponse> => postObserveLogsSearch(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeLogsTimelineQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveLogsTimelineRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeLogsTimeline(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveLogsTimelineResponse> =>
      postObserveLogsTimeline(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeLogDetailQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveLogDetailRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeLogDetail(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveLogDetailResponse> => postObserveLogDetail(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeTracesSearchQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveTracesSearchRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeTracesSearch(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveTracesSearchResponse> =>
      postObserveTracesSearch(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeSpansSearchQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveSpansSearchRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeSpansSearch(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveSpansSearchResponse> =>
      postObserveSpansSearch(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeTracesSummaryQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveTracesSummaryRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeTracesSummary(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveTracesSummaryResponse> =>
      postObserveTracesSummary(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeAttributeKeysQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveAttributeKeysRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeAttributeKeys(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveAttributeKeysResponse> =>
      postObserveAttributeKeys(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeMetricNamesQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveMetricNamesRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeMetricNames(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveMetricNamesResponse> =>
      postObserveMetricNames(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeMetricPointsQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveMetricPointsRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeMetricPoints(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveMetricPointsResponse> =>
      postObserveMetricPoints(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeMetricSeriesQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveMetricSeriesRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeMetricSeries(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveMetricSeriesResponse> =>
      postObserveMetricSeries(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function observeMetricGroupKeysQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ObserveMetricGroupKeysRequest,
) {
  return queryOptions({
    queryKey: queryKeys.observeMetricGroupKeys(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<ObserveMetricGroupKeysResponse> =>
      postObserveMetricGroupKeys(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function traceSpansInfiniteQueryOptions(
  tenantKey: string,
  viewerId: string,
  traceId: string,
  params: TraceSpansParams,
) {
  return infiniteQueryOptions({
    queryKey: queryKeys.traceSpans(tenantKey, viewerId, traceId, params),
    queryFn: ({ pageParam, signal }): Promise<TraceSpansPageResponse> =>
      postTraceSpansPage(
        tenantKey,
        traceId,
        {
          limit: TRACE_SPANS_PAGE_LIMIT,
          ...(pageParam ? { cursor: pageParam } : {}),
          ...(params.highlight_from ? { highlight_from: params.highlight_from } : {}),
          ...(params.highlight_to ? { highlight_to: params.highlight_to } : {}),
          ...(params.highlight_filters ? { highlight_filters: params.highlight_filters } : {}),
        },
        signal,
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.analytical,
  });
}

export function traceSpanDetailQueryOptions(
  tenantKey: string,
  viewerId: string,
  traceId: string,
  spanId: string,
) {
  return queryOptions({
    queryKey: queryKeys.traceSpanDetail(tenantKey, viewerId, traceId, spanId),
    queryFn: ({ signal }): Promise<TraceSpanDetailResponse> =>
      getTraceSpanDetail(tenantKey, traceId, spanId, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function rumExplorerQueryOptions(tenantKey: string, viewerId: string, query: RumExplorerQuery) {
  return queryOptions({
    queryKey: queryKeys.rumExplorer(tenantKey, viewerId, query),
    queryFn: ({ signal }): Promise<RumExplorer> => getRumExplorer(tenantKey, query, signal),
    // Another session, error or tab of one application keeps the page up; another tenant, viewer or application never shows here.
    placeholderData: (previous: RumExplorer | undefined, previousQuery) => {
      const [, tenant, viewer, , , last] = previousQuery?.queryKey ?? [];
      return tenant === tenantKey && viewer === viewerId && last?.app === query.app ? previous : undefined;
    },
    ...CACHE_TIERS.analytical,
  });
}

/* ── Home, Dashboards, Analytics, Bifrost, Cards, Short Links ──────────── */

export function homeSelectionQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.homeSelection(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<AnalyticsHome> => getAnalyticsHome(tenantKey, signal),
    ...CACHE_TIERS.settings,
  });
}

export function usageQueryOptions(tenantKey: string, viewerId: string, query: UsageQuery) {
  return queryOptions({
    queryKey: queryKeys.usage(tenantKey, viewerId, query),
    queryFn: ({ signal }): Promise<UsageReport> => getUsage(tenantKey, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** Accepted ingress this UTC month and storage now, without the full report. */
export function usageSummaryQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.usageSummary(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<UsageSummary> => getUsageSummary(tenantKey, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** The stored objects this member may see. Each opening reads them again, since any member may delete one. */
export function storedObjectsQueryOptions(tenantKey: string, viewerId: string) {
  return infiniteQueryOptions({
    queryKey: queryKeys.storedObjects(tenantKey, viewerId),
    queryFn: ({ pageParam, signal }): Promise<StoredObjectPage> => listStoredObjects(tenantKey, { cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    staleTime: 0,
    gcTime: 0,
  });
}

/** Whether an unpaid renewal still holds the workspace back or will. */
export const isUnpaid = ({ delinquency }: SubscriptionStatus) => delinquency != null && delinquency.settled_at == null;

/**
 * Whether an unpaid workspace has something its administrators can still pay:
 * its failed renewal until the subscription closes, then the invoice shown, and
 * nothing once it waits for operator review.
 */
export function owesPayment(status: SubscriptionStatus): boolean {
  const { delinquency, invoice } = status;
  if (!isUnpaid(status) || delinquency?.stage === 'review') return false;
  return delinquency?.stage !== 'closed' || (invoice != null && Number(invoice.subtotal) > 0 && invoice.receipt?.paid_at == null);
}

/**
 * The workspace's subscription, whose offers are quotes the server honors only
 * for minutes. Shown, it is read again every five minutes and on coming back to
 * the tab; unseen, it is dropped as soon. While a payment is waiting to be
 * confirmed, which for an unpaid invoice is after the browser `returned` from
 * the billing portal, it is read every five seconds.
 */
export function subscriptionQueryOptions(tenantKey: string, viewerId: string, returned = false) {
  return queryOptions({
    queryKey: queryKeys.subscription(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<SubscriptionStatus> => getSubscription(tenantKey, signal),
    refetchInterval: ({ state: { data } }) => (data && (data.pending || (returned && owesPayment(data))) ? 5_000 : 300_000),
    refetchOnWindowFocus: true,
    ...CACHE_TIERS.progress,
  });
}

/** The workspace's deletion, always read again when shown; every minute while one is under way, so its last day turns into its end. */
export function deletionQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.deletion(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<WorkspaceDeletionStatus> => getWorkspaceDeletion(tenantKey, signal),
    refetchInterval: (query) => (['pending', 'removing'].includes(query.state.data?.deletion?.state ?? '') ? 60_000 : false),
    ...CACHE_TIERS.settings,
    staleTime: 0,
  });
}

export function homeServicesQueryOptions(tenantKey: string, viewerId: string, req: HomeServicesRequest) {
  return queryOptions({
    queryKey: queryKeys.homeServices(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<HomeServicesResponse> => postHomeServices(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function cardInventoryQueryOptions(tenantKey: string, viewerId: string) {
  return queryOptions({
    queryKey: queryKeys.cardInventory(tenantKey, viewerId),
    queryFn: ({ signal }): Promise<CardInventoryResponse> => getCardInventory(tenantKey, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function analyticsAssetsQueryOptions(
  tenantKey: string,
  viewerId: string,
  kind?: AnalyticsAssetKind,
  cursor?: string,
) {
  return queryOptions({
    queryKey: queryKeys.analyticsAssets(tenantKey, viewerId, kind ?? 'all', cursor ?? null),
    queryFn: ({ signal }): Promise<AnalyticsAssetList> =>
      listAnalyticsAssets(tenantKey, { kind, after: cursor }, signal),
    ...CACHE_TIERS.settings,
  });
}

/** The saved library, most recently saved first, one server page at a time. */
export function analyticsLibraryQueryOptions(tenantKey: string, viewerId: string, query: ListAnalyticsAssetsQuery) {
  return infiniteQueryOptions({
    queryKey: queryKeys.analyticsLibrary(tenantKey, viewerId, query),
    queryFn: ({ pageParam, signal }): Promise<AnalyticsAssetList> =>
      listAnalyticsAssets(tenantKey, { ...query, after: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

export function cardByUidQueryOptions(
  tenantKey: string,
  viewerId: string,
  kind: string,
  cardUid: string,
) {
  return queryOptions({
    queryKey: queryKeys.cardByUid(tenantKey, viewerId, kind, cardUid),
    queryFn: ({ signal }): Promise<GetCardResponse> => getCardByUid(tenantKey, kind, cardUid, signal),
    ...CACHE_TIERS.settings,
  });
}

/** One Card version by the identity a link carries: its UID when it names one, else its exact reference. */
export function exactCardQueryOptions(tenantKey: string, viewerId: string, card: ExactCard) {
  const { kind, name, version, uid } = card;
  return queryOptions({
    queryKey: uid
      ? queryKeys.cardByUid(tenantKey, viewerId, kind, uid)
      : queryKeys.cardByRef(tenantKey, viewerId, kind, name ?? '', version ?? ''),
    queryFn: ({ signal }): Promise<GetCardResponse> =>
      uid
        ? getCardByUid(tenantKey, kind, uid, signal)
        : getCardByRef(tenantKey, kind, name ?? '', version ?? '', signal),
    ...CACHE_TIERS.settings,
  });
}

/** Rows on one page of a Card list. */
const CARD_PAGE_LIMIT = 50;

export function cardListQueryOptions(tenantKey: string, viewerId: string, query: ListCardsRequest) {
  return infiniteQueryOptions({
    queryKey: queryKeys.cardList(tenantKey, viewerId, query),
    queryFn: ({ pageParam, signal }): Promise<ListCardsResponse> =>
      listCards(tenantKey, { ...query, limit: CARD_PAGE_LIMIT, cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

/** Cards that reference one exact Card, by kind then name. */
export function inboundCardsQueryOptions(tenantKey: string, viewerId: string, card: CardRef) {
  const request: RelatedCardsRequest = { card_ref: card, direction: 'inbound' };
  return infiniteQueryOptions({
    queryKey: queryKeys.relatedCards(tenantKey, viewerId, request),
    queryFn: ({ pageParam, signal }): Promise<RelatedCardsResponse> =>
      postRelatedCards(tenantKey, { ...request, cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

export function cardFilesQueryOptions(tenantKey: string, viewerId: string, cardUid: string) {
  return queryOptions({
    queryKey: queryKeys.cardFiles(tenantKey, viewerId, cardUid),
    queryFn: ({ signal }): Promise<ArtifactInventoryResponse> => listCardFiles(tenantKey, cardUid, signal),
    ...CACHE_TIERS.settings,
  });
}

/** The first bounded part of one stored file, as the server reads it. */
export function cardFilePreviewQueryOptions(tenantKey: string, viewerId: string, cardUid: string, path: string) {
  return queryOptions({
    queryKey: queryKeys.cardFilePreview(tenantKey, viewerId, cardUid, path),
    queryFn: ({ signal }): Promise<CardFilePreview> =>
      postCardFilePreview(tenantKey, { card_uid: cardUid, relative_path: path, selection: 'auto' }, signal),
    ...CACHE_TIERS.settings,
  });
}

/* ── Experiment Runs ───────────────────────────────────────────────────── */

export function runListQueryOptions(tenantKey: string, viewerId: string, query: RunQuery) {
  return queryOptions({
    queryKey: queryKeys.runList(tenantKey, viewerId, query),
    queryFn: ({ signal }): Promise<RunSummaryPage> => postRunSearch(tenantKey, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** One Run with its linked Cards and hardware state. */
export function runQueryOptions(tenantKey: string, viewerId: string, runId: string) {
  return queryOptions({
    queryKey: queryKeys.run(tenantKey, viewerId, runId),
    queryFn: ({ signal }): Promise<RunRecord> => getRun(tenantKey, runId, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** The selected Runs of one Experiment in the order chosen. Opening one of them later reads nothing again. */
export function runComparisonQueryOptions(
  tenantKey: string,
  viewerId: string,
  experimentUid: string,
  runIds: readonly string[],
) {
  return queryOptions({
    queryKey: queryKeys.runComparison(tenantKey, viewerId, experimentUid, runIds),
    queryFn: async ({ client, signal }): Promise<CompareRunsResponse> => {
      const compared = await postCompareRuns(tenantKey, { experiment_uid: experimentUid, run_ids: runIds }, signal);
      if (compared.runs.length !== runIds.length) {
        throw new SpaHttpError(200, localFailureDisplay('malformed'), 'malformed', null);
      }
      for (const each of compared.runs) {
        if ('run' in each) client.setQueryData(queryKeys.run(tenantKey, viewerId, each.run.run_id), each.run);
      }
      return compared;
    },
    ...CACHE_TIERS.analytical,
  });
}

/** One page of a Run's current files, or the file at one exact path. */
export function runFilesQueryOptions(tenantKey: string, viewerId: string, runId: string, query: RunFilesQuery) {
  return queryOptions({
    queryKey: queryKeys.runFiles(tenantKey, viewerId, runId, query),
    queryFn: ({ signal }): Promise<RunFilePage> => getRunFiles(tenantKey, runId, query, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** A Run's current tables, page by page, or the table at one exact `path`. */
export function runTablesQueryOptions(tenantKey: string, viewerId: string, runId: string, path: string | null) {
  return infiniteQueryOptions({
    queryKey: queryKeys.runTables(tenantKey, viewerId, runId, path),
    queryFn: ({ pageParam, signal }): Promise<RunTablePage> =>
      postRunTables(tenantKey, runId, path === null ? { cursor: pageParam } : { path }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.analytical,
  });
}

/** The first rows the Run wrote to the table its path held when it was listed. */
export function runTablePreviewQueryOptions(
  tenantKey: string,
  viewerId: string,
  runId: string,
  { path, table_uid }: Pick<RunTable, 'path' | 'table_uid'>,
) {
  return queryOptions({
    queryKey: queryKeys.runTablePreview(tenantKey, viewerId, runId, path, table_uid),
    queryFn: ({ signal }): Promise<RunTablePreview> => postRunTablePreview(tenantKey, runId, { path, table_uid }, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function runHardwareQueryOptions(tenantKey: string, viewerId: string, runId: string) {
  return infiniteQueryOptions({
    queryKey: queryKeys.runHardware(tenantKey, viewerId, runId),
    queryFn: ({ pageParam, signal }): Promise<HardwareSamplePage> =>
      postRunHardware(tenantKey, runId, { cursor: pageParam }, signal),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (last) => last.next_cursor ?? undefined,
    ...CACHE_TIERS.analytical,
  });
}

export function analyticsAssetQueryOptions(
  tenantKey: string,
  viewerId: string,
  id: string,
  revision: number | null = null,
) {
  return queryOptions({
    queryKey: queryKeys.analyticsAsset(tenantKey, viewerId, id, revision),
    queryFn: ({ signal }): Promise<AnalyticsAsset> => getAnalyticsAsset(tenantKey, id, revision, signal),
    ...CACHE_TIERS.settings,
  });
}

/**
 * Publish one saved revision. Its own revision entry is immutable, so older
 * revisions are never touched; the latest entry only moves forward.
 */
export function publishSavedAsset(
  client: QueryClient,
  tenantKey: string,
  viewerId: string,
  updated: AnalyticsAsset,
): void {
  const id = updated.summary.id;
  const latestKey = queryKeys.analyticsAsset(tenantKey, viewerId, id, null);
  // Cancelling restores the pre-fetch state synchronously, so it must precede the writes.
  void client.cancelQueries({ queryKey: latestKey, exact: true });
  client.setQueryData(queryKeys.analyticsAsset(tenantKey, viewerId, id, updated.revision), updated);
  const existing = client.getQueryData<AnalyticsAsset>(latestKey);
  if (!existing || updated.revision >= existing.revision) client.setQueryData(latestKey, updated);
  void client.invalidateQueries({ queryKey: queryKeys.analyticsAssetsPrefix(tenantKey, viewerId) });
  void client.invalidateQueries({ queryKey: queryKeys.homeSelection(tenantKey, viewerId) });
}

/**
 * Drop every cached revision of an asset the server withdrew, and every run of it
 * as a dashboard, so showing any of them again takes a new authorized read.
 *
 * An observed entry is reset only while it holds data. One already refused holds
 * none, and resetting it would repeat the refused read without end.
 */
export function evictAnalyticsAsset(client: QueryClient, tenantKey: string, viewerId: string, id: string): void {
  const cached = client.getQueryCache().findAll({ queryKey: queryKeys.analyticsAssetPrefix(tenantKey, viewerId, id) });
  for (const query of cached) {
    const entry = { queryKey: query.queryKey, exact: true };
    if (query.getObserversCount() === 0) client.removeQueries(entry);
    else if (query.state.data !== undefined) void client.resetQueries(entry);
  }
  client.removeQueries({
    queryKey: queryKeys.dashboardExecPrefix(tenantKey, viewerId, id),
    predicate: (query) => query.getObserversCount() === 0,
  });
}

/** One explicit Workbench run. Each run is its own entry, so starting another or leaving aborts it. */
export function analyticsRunQueryOptions(
  tenantKey: string,
  viewerId: string,
  runId: number,
  req: ExecuteAnalyticsRequest,
) {
  return queryOptions({
    queryKey: queryKeys.analyticsRun(tenantKey, viewerId, runId, req),
    queryFn: ({ signal }): Promise<AnalyticsExecution> => postExecuteAnalytics(tenantKey, req, signal),
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: 0,
    retry: false,
  });
}

/**
 * One dashboard's results, keyed by what decides them. `displayedRevision` is
 * only what a new request names: a save that changes layout alone keeps the
 * same entry, whatever state its run is in.
 */
export function dashboardExecQueryOptions(
  tenantKey: string,
  viewerId: string,
  runIdentity: DashboardRunIdentity,
  displayedRevision: number,
) {
  return queryOptions({
    queryKey: queryKeys.dashboardExec(tenantKey, viewerId, runIdentity),
    queryFn: ({ signal }): Promise<DashboardExecution> =>
      postExecuteDashboard(
        tenantKey,
        runIdentity.dashboardId,
        {
          revision: displayedRevision,
          selections: runIdentity.selections,
          ...(Object.keys(runIdentity.variableText).length > 0
            ? { variable_text: runIdentity.variableText }
            : {}),
        },
        signal,
      ),
    retryOnMount: false,
    ...CACHE_TIERS.analytical,
  });
}

export function dashboardDefinitionExecutionQueryOptions(
  tenantKey: string,
  viewerId: string,
  req: ExecuteDashboardDefinitionRequest,
) {
  return queryOptions({
    queryKey: queryKeys.dashboardDefinitionExecution(tenantKey, viewerId, req),
    queryFn: ({ signal }): Promise<DashboardExecution> =>
      postExecuteDashboardDefinition(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

/** Tables on one page of the listing. */
const TABLE_PAGE_LIMIT = 100;

/** Authorized tables whose fully-qualified name starts with `prefix`, in name order. */
export function bifrostTablesQueryOptions(tenantKey: string, viewerId: string, prefix = '') {
  return infiniteQueryOptions({
    queryKey: queryKeys.bifrostTables(tenantKey, viewerId, prefix),
    queryFn: ({ pageParam, signal }): Promise<BifrostTableEntry[]> =>
      listBifrostTables(tenantKey, prefix, pageParam, TABLE_PAGE_LIMIT, signal),
    initialPageParam: '',
    // The listing has no cursor: a full page may have more tables after its last name.
    getNextPageParam: (page) => {
      const last = page.at(-1);
      return last && page.length === TABLE_PAGE_LIMIT ? `${last.namespace}.${last.name}` : undefined;
    },
    ...CACHE_TIERS.settings,
  });
}

export function bifrostTableDescriptionQueryOptions(
  tenantKey: string,
  viewerId: string,
  namespace: string,
  name: string,
) {
  return queryOptions({
    queryKey: queryKeys.bifrostTableDescription(tenantKey, viewerId, namespace, name),
    queryFn: ({ signal }): Promise<BifrostTableDescription> =>
      describeBifrostTable(tenantKey, namespace, name, signal),
    ...CACHE_TIERS.settings,
  });
}

export function shortLinkQueryOptions(tenantKey: string, viewerId: string, linkId: string) {
  return queryOptions({
    queryKey: queryKeys.shortLink(tenantKey, viewerId, linkId),
    queryFn: ({ signal }): Promise<ResolvedShortLink> => getShortLink(tenantKey, linkId, signal),
    staleTime: 0,
    gcTime: 0,
  });
}

/* ── Gateway administration ────────────────────────────────────────────── */

export function gatewayUsageSummaryQueryOptions(tenantKey: string, viewerId: string, req: GatewayUsageSummaryRequest) {
  return queryOptions({
    queryKey: queryKeys.gatewayUsageSummary(tenantKey, viewerId, req),
    queryFn: ({ signal }) => postGatewayUsageSummary(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

export function gatewayUsageModelsQueryOptions(tenantKey: string, viewerId: string, req: GatewayUsageModelsRequest) {
  return queryOptions({
    queryKey: queryKeys.gatewayUsageModels(tenantKey, viewerId, req),
    queryFn: ({ signal }) => postGatewayUsageModels(tenantKey, req, signal),
    ...CACHE_TIERS.analytical,
  });
}

const FIRST_PAGE = undefined as string | undefined;

/** Deployment names to filter by, and this server's recording counts. */
export function gatewayOverviewViewQueryOptions(tenantKey: string, viewerId: string) {
  return infiniteQueryOptions({
    queryKey: queryKeys.gatewayView(tenantKey, viewerId, 'overview'),
    queryFn: ({ pageParam, signal }) => getGatewayOverviewView(tenantKey, { after: pageParam }, signal),
    initialPageParam: FIRST_PAGE,
    getNextPageParam: (last) => last.next ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

export function gatewayDeploymentsViewQueryOptions(tenantKey: string, viewerId: string) {
  return infiniteQueryOptions({
    queryKey: queryKeys.gatewayView(tenantKey, viewerId, 'deployments'),
    queryFn: ({ pageParam, signal }) => getGatewayDeploymentsView(tenantKey, { after: pageParam }, signal),
    initialPageParam: FIRST_PAGE,
    getNextPageParam: (last) => last.next ?? undefined,
    // Cooldown is this server's state now, not a stored setting.
    ...CACHE_TIERS.progress,
  });
}

/** The stored policies with their consumption; later pages add only more deployments to choose from. */
export function gatewayControlsViewQueryOptions(tenantKey: string, viewerId: string) {
  return infiniteQueryOptions({
    queryKey: queryKeys.gatewayView(tenantKey, viewerId, 'controls'),
    queryFn: ({ pageParam, signal }) => getGatewayControlsView(tenantKey, { after: pageParam }, signal),
    initialPageParam: FIRST_PAGE,
    getNextPageParam: (last) => last.next ?? undefined,
    ...CACHE_TIERS.progress,
  });
}

export function gatewayPricingViewQueryOptions(tenantKey: string, viewerId: string, query: GatewayViewQuery) {
  return queryOptions({
    queryKey: queryKeys.gatewayPricing(tenantKey, viewerId, query),
    queryFn: ({ signal }) => getGatewayPricingView(tenantKey, query, signal),
    ...CACHE_TIERS.settings,
  });
}

/* ── Principals and roles to choose from ───────────────────────────────── */

const PRINCIPAL_CHOICE_PAGE = 100;

/** People and Service accounts to choose from; a change to any account rereads them. */
export function principalChoicesQueryOptions(tenantKey: string, viewerId: string) {
  return infiniteQueryOptions({
    queryKey: [...queryKeys.access(tenantKey, viewerId, 'accounts'), 'choices'] as const,
    queryFn: ({ pageParam, signal }) =>
      getPrincipalChoices(tenantKey, { after: pageParam, limit: PRINCIPAL_CHOICE_PAGE }, signal),
    initialPageParam: FIRST_PAGE,
    getNextPageParam: (last) => last.next ?? undefined,
    ...CACHE_TIERS.settings,
  });
}

/** Most ids one request resolves. */
const PRINCIPAL_NAME_BATCH = 200;

/** The names of exactly `ids`, in one request. */
export function principalNamesQueryOptions(tenantKey: string, viewerId: string, ids: readonly string[]) {
  const batch = ids.toSorted().slice(0, PRINCIPAL_NAME_BATCH);
  return queryOptions({
    queryKey: queryKeys.principalNames(tenantKey, viewerId, batch),
    queryFn: ({ signal }) => getPrincipalChoices(tenantKey, { ids: batch.join(','), limit: PRINCIPAL_NAME_BATCH }, signal),
    enabled: batch.length > 0,
    ...CACHE_TIERS.settings,
  });
}
