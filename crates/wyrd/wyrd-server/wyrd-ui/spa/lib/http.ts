/**
 * Single browser same-origin JSON transport and decode boundary.
 *
 * Every domain request binds its HTTP method, path, generated request/query
 * payload, expected success status code, and generated response type here.
 * Untrusted JSON is decoded once, server HTTP errors are narrowed through
 * `@spa/lib/problems`, and cancellation, network failure, and malformed
 * replies are surfaced distinctly without fabricating server problems.
 */
import type {
  AccessCounts,
  AccessSummary,
  AgentSpec,
  AnalyticsAsset,
  AnalyticsAssetList,
  AnalyticsExecution,
  AnalyticsHome,
  ApprovalReceipt,
  ArtifactInventoryResponse,
  ArtifactSpec,
  BifrostTableDescription,
  BifrostTableEntry,
  BrowserLoginRequest,
  BrowserLoginResponse,
  BrowserLogoutRequest,
  BrowserSessionQuery,
  BrowserSessionsResponse,
  BrowserSessionView,
  CancelExecutionResponse,
  BillingPortalResponse,
  ChangeSubscriptionRequest,
  ChangeSubscriptionResponse,
  CardFilePreview,
  CardFilePreviewRequest,
  CardInventoryResponse,
  CardKind,
  CodeReviewReport,
  CompareRunsRequest,
  CompareRunsResponse,
  Confidence,
  ConfigureMailRelayRequest,
  ConfigureSocialProviderRequest,
  ConnectionActivate,
  ConnectionInput,
  ConnectionTestRequest,
  ConnectionTestResponse,
  ContactRequest,
  ContactVerifyRequest,
  Coverage,
  CreateAnalyticsAssetRequest,
  CreateDestinationRequest,
  CreateRoleBindingRequest,
  CreateServicePrincipalRequest,
  CreateServicePrincipalResponse,
  CreateShortLinkRequest,
  CreateShortLinkResponse,
  CreateUserCredentialRequest,
  CreateUserInvitationRequest,
  CredentialListQuery,
  CredentialListResponse,
  CurrentUserProfile,
  DashboardExecution,
  DataSpec,
  DecideApprovalRequest,
  DestinationDeliveryDetail,
  DestinationId,
  DestinationPage,
  DestinationQuery,
  DestinationTestRequest,
  DestinationTestResult,
  DestinationView,
  DiscoveryPage,
  DiscoveryQuery,
  DiscoveryRequest,
  DiscoveryVerifyRequest,
  DownloadInitResponse,
  EnableSocialProviderRequest,
  ExecuteAnalyticsRequest,
  ExecuteDashboardDefinitionRequest,
  ExecuteDashboardRequest,
  ExecutionDriftHistoryResponse,
  ExecutionDriftQuery,
  ExecutionGroupMemberPage,
  ExecutionGroupMembersQuery,
  ExecutionInputSlotResponse,
  ExecutionInspectionQuery,
  ExecutionPageQuery,
  ExecutionPublicationTextResponse,
  ExecutionReviewAssociationResponse,
  ExperimentSpec,
  Finding,
  FindingFeedback,
  FindingFeedbackPage,
  FindingFeedbackQuery,
  GatewayControlsView,
  GatewayDeploymentsView,
  GatewayFallbackPolicy,
  GatewayCapturePolicyWrite,
  GatewayGovernancePatch,
  GatewayOverviewView,
  GatewayPriceRetirement,
  GatewayPriceVersionWrite,
  GatewayPricingView,
  GatewayUsageModelsRequest,
  GatewayUsageModelsResponse,
  GatewayUsageSummaryRequest,
  GatewayUsageSummaryResponse,
  GatewayViewQuery,
  GetCardResponse,
  GithubConnectionView,
  GithubConnectResponse,
  HardwareSamplePage,
  HomeServicesRequest,
  HomeServicesResponse,
  HumanConnectionsResponse,
  HumanConnectionView,
  InvocationPage,
  IssuedCredential,
  IssuedUserInvitation,
  IssuedUserInvitations,
  JsonValue,
  LatestDeliveriesRequest,
  LatestDeliveriesResponse,
  ListAnalyticsAssetsQuery,
  ListCardsRequest,
  ListCardsResponse,
  ListRepositoriesRequest,
  ListRepositoriesResponse,
  LoginInitResponse,
  LoginMethodsQuery,
  LoginMethodsResponse,
  LoginPolicyChange,
  LoginPolicyView,
  LoginSettings,
  LoginSettingsInput,
  MailSettings,
  MailTestRequest,
  MailTestResponse,
  McpSpec,
  MetricHistoriesRequest,
  MetricHistoriesResponse,
  MetricHistoryQuery,
  MetricPointPage,
  ModelSpec,
  ObserveAttributeKeysRequest,
  ObserveAttributeKeysResponse,
  ObserveFacetValuesRequest,
  ObserveFacetValuesResponse,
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
  ObserveSpansSearchRequest,
  ObserveSpansSearchResponse,
  ObserveTracesSearchRequest,
  ObserveTracesSearchResponse,
  ObserveTracesSummaryRequest,
  ObserveTracesSummaryResponse,
  OperatorConnectionId,
  OperatorConnectionPage,
  OperatorConnectionQuery,
  OperatorConnectionView,
  OperatorDispatchId,
  OperatorResourcesView,
  PasswordChangeRequest,
  PasswordLoginRequest,
  PasswordResetCodeRequest,
  PasswordResetRequest,
  PasswordSignupRequest,
  MetricsQueryRequest,
  MetricsQueryResponse,
  PermissionCatalog,
  PlatformBrowserSessionView,
  PlatformCallbackRequest,
  PlatformOverview,
  PlatformPasswordLoginRequest,
  PlatformPasswordReauthRequest,
  PlatformPrincipalListResponse,
  PlatformPrincipalQuery,
  PlatformSignInMethods,
  PrincipalChoicePage,
  PrincipalChoiceQuery,
  PrincipalPage,
  PrincipalQuery,
  PromptSpec,
  ProofStatusResponse,
  ProviderCredentialInventory,
  ProviderCredentialView,
  ProviderCredentialWrite,
  Publication,
  PublicationPage,
  PublicationSelector,
  PullRequestReviewMembersRequest,
  PullRequestReviewMembersResponse,
  PutRoleRequest,
  PutTableExpirationRequest,
  PutTenantResourcesRequest,
  RegisterPlatformAdminRequest,
  RegisterPlatformAdminResponse,
  RelatedCardsRequest,
  RelatedCardsResponse,
  Remediation,
  ReplaceOwnerInvitationRequest,
  ReplaceTrustedIssuerSecretRequest,
  RepositorySpec,
  ReservedTenant,
  ReserveTenantRequest,
  ResolvedShortLink,
  RevokePrincipalRequest,
  RoleList,
  RoleQuery,
  RoleView,
  RumExplorer,
  RumExplorerQuery,
  RunFilePage,
  RunFilesQuery,
  RunHardwareRequest,
  RunQuery,
  RunRecord,
  RunSummaryPage,
  RunTablePage,
  RunTablePreview,
  RunTablePreviewRequest,
  RunTablesRequest,
  SaveFindingFeedbackRequest,
  SearchDeliveriesRequest,
  SearchDeliveriesResponse,
  SearchDestinationReferencesRequest,
  SearchDestinationReferencesResponse,
  SearchDestinationTestsRequest,
  SearchDestinationTestsResponse,
  SearchPullRequestReviewsRequest,
  SearchPullRequestReviewsResponse,
  SelectAnalyticsHomeRequest,
  ServiceSpec,
  SetPlatformPasswordRequest,
  SetPlatformPrincipalStatusRequest,
  SetTenantStatusRequest,
  Severity,
  SignupBeginRequestEmail,
  SignupBeginRequestSocial,
  SignupCompleteRequest,
  SignupCompleteResponse,
  SignupProofResponse,
  SubscriptionStatus,
  RequestWorkspaceDeletion,
  WorkspaceDeletionStatus,
  SignupVerifyRequest,
  SocialProvider,
  SocialProvidersResponse,
  SocialProviderTestRequest,
  SocialProviderTestResponse,
  SocialProviderView,
  SourceAnchor,
  Spec,
  SuggestedEdit,
  TableExpirationList,
  TableExpirationListQuery,
  TableExpirationView,
  TenantDefaultRetention,
  ServerTraceDetail,
  TelemetryStatus,
  TenantListQuery,
  TenantListResponse,
  TraceSearchRequest,
  TraceSearchResponse,
  TraceSpanDetailResponse,
  TraceSpansPageRequest,
  TraceSpansPageResponse,
  TrustedIssuerPage,
  TrustedIssuerQuery,
  TrustedIssuerView,
  UpdateAnalyticsAssetRequest,
  UpdateDestinationRequest,
  UpdateOperatorConnectionRequest,
  StoredObjectPage,
  StoredObjectQuery,
  UsageQuery,
  UsageReport,
  UsageSummary,
  UserInvitationList,
  VerificationDetails,
  VerificationExecutionState,
  VerifierSpec,
  VerifySearchRequest,
  VerifySearchResponse,
  VerifySummaryRequest,
  VerifySummaryResponse,
  VerifyValuesRequest,
  VerifyValuesResponse,
} from '@spa/generated/contracts';
import {
  credentialItemPath,
  credentialsPath,
  principalCredentialsBasePath,
} from './account';
import {
  classifyHttpError,
  isAbortError,
  localFailureDisplay,
  parseProblem,
  SpaHttpError,
} from './problems';

type RequestMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

async function readResponseText(response: Response): Promise<string> {
  try {
    return await response.text();
  } catch (cause) {
    if (isAbortError(cause)) {
      throw new SpaHttpError(0, localFailureDisplay('aborted'), 'aborted', null);
    }
    throw new SpaHttpError(0, localFailureDisplay('network'), 'network', null);
  }
}

/**
 * `JSON.parse` keeping each integer a double cannot hold as an exact `bigint`.
 * The browser hands the reviver the literal it read; one that does not cannot
 * read such a reply, which is refused rather than shown rounded.
 */
function parseExactIntegers(text: string): unknown {
  const exact = (_key: string, value: unknown, literal?: { readonly source?: string }) => {
    if (typeof value !== 'number' || !Number.isInteger(value) || Number.isSafeInteger(value)) return value;
    if (!literal?.source || !/^-?\d+$/.test(literal.source)) throw new SyntaxError('an integer is not exact');
    return BigInt(literal.source);
  };
  return JSON.parse(text, exact as (key: string, value: unknown) => unknown);
}

/** `JSON.stringify` writing each exact `bigint` as the integer literal it was read from. */
function stringifyExact(body: unknown): string {
  const { rawJSON } = JSON as unknown as { rawJSON: (text: string) => unknown };
  return JSON.stringify(body, (_key, value: unknown) => (typeof value === 'bigint' ? rawJSON(String(value)) : value));
}

/**
 * Execute one same-origin fetch, surfacing abort, network failure, server
 * problems, unexpected 2xx status codes, and malformed JSON bodies distinctly.
 * `exactIntegers` decodes a contract whose counts the generated types declare
 * as `number | bigint`.
 */
async function sendSameOrigin(
  method: RequestMethod,
  path: string,
  expectedStatus: number,
  options: { body?: unknown; signal?: AbortSignal; expectEmpty?: boolean; exactIntegers?: boolean; createOnly?: boolean } = {},
): Promise<unknown> {
  let response: Response;
  try {
    response = await fetch(path, {
      method,
      credentials: 'same-origin',
      headers: {
        accept: 'application/json',
        ...(options.body !== undefined && { 'content-type': 'application/json' }),
        ...(options.createOnly && { 'if-none-match': '*' }),
      },
      body: options.body === undefined ? undefined : stringifyExact(options.body),
      signal: options.signal,
    });
  } catch (cause) {
    if (isAbortError(cause)) {
      throw new SpaHttpError(0, localFailureDisplay('aborted'), 'aborted', null);
    }
    throw new SpaHttpError(0, localFailureDisplay('network'), 'network', null);
  }

  if (!response.ok) {
    const rawText = await readResponseText(response);
    let rawError: unknown = null;
    if (rawText.trim().length > 0) {
      try {
        rawError = JSON.parse(rawText);
      } catch {
        rawError = null;
      }
    }
    const problem = parseProblem(response.status, rawError);
    throw new SpaHttpError(response.status, problem, classifyHttpError(response.status, problem), problem);
  }

  if (response.status !== expectedStatus) {
    throw new SpaHttpError(response.status, localFailureDisplay('malformed'), 'malformed', null);
  }

  if (options.expectEmpty) {
    return undefined;
  }

  const rawText = await readResponseText(response);
  let parsed: unknown;
  try {
    parsed = options.exactIntegers ? parseExactIntegers(rawText) : JSON.parse(rawText);
  } catch {
    throw new SpaHttpError(response.status, localFailureDisplay('malformed'), 'malformed', null);
  }
  return parsed;
}

function malformed(status: number): never {
  throw new SpaHttpError(status, localFailureDisplay('malformed'), 'malformed', null);
}

function expectObject(value: unknown, status: number): Record<string, unknown> {
  if (!isRecord(value)) malformed(status);
  return value;
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === 'string');
}

function isOptionalStringArray(value: unknown): boolean {
  return value === undefined || value === null || isStringArray(value);
}

function isBrowserSessionViewRecord(value: unknown): boolean {
  return (
    isRecord(value) &&
    typeof value.tenant === 'string' &&
    typeof value.principal_id === 'string' &&
    typeof value.credential === 'string'
  );
}

function decodeBrowserSessionView(value: unknown, status: number): BrowserSessionView {
  if (!isBrowserSessionViewRecord(value)) malformed(status);
  return value as unknown as BrowserSessionView;
}

function decodeBrowserLogin(value: unknown, status: number): BrowserLoginResponse {
  const raw = expectObject(value, status);
  if (typeof raw.authorization_url !== 'string') malformed(status);
  return raw as unknown as BrowserLoginResponse;
}

function decodeProofStatus(value: unknown, status: number): ProofStatusResponse {
  const raw = expectObject(value, status);
  if (typeof raw.status !== 'string') malformed(status);
  return raw as unknown as ProofStatusResponse;
}

function decodeDiscoveryPage(value: unknown, status: number): DiscoveryPage {
  const raw = expectObject(value, status);
  if (
    !Array.isArray(raw.workspaces) ||
    !raw.workspaces.every((item) => isRecord(item) && typeof item.tenant === 'string')
  ) {
    malformed(status);
  }
  return raw as unknown as DiscoveryPage;
}

function isCredentialSummaryRecord(value: unknown): boolean {
  return (
    isRecord(value) &&
    typeof value.id === 'string' &&
    isOptionalStringArray(value.permission_ceiling)
  );
}

/** `GET /auth/browser/methods[?tenant=<key>]` (200). */
export async function getLoginMethods(
  query: LoginMethodsQuery,
  signal?: AbortSignal,
): Promise<LoginMethodsResponse> {
  const qs = query.tenant ? `?tenant=${encodeURIComponent(query.tenant)}` : '';
  const raw = expectObject(await sendSameOrigin('GET', `/auth/browser/methods${qs}`, 200, { signal }), 200);
  if (
    typeof raw.password !== 'boolean' ||
    !isStringArray(raw.providers) ||
    !isOptionalStringArray(raw.signup_providers)
  ) {
    malformed(200);
  }
  return raw as unknown as LoginMethodsResponse;
}

/** `GET /auth/browser/session[?tenant=<key>]` (200). */
export async function getBrowserSessions(
  query: BrowserSessionQuery,
  signal?: AbortSignal,
): Promise<BrowserSessionsResponse> {
  const qs = query.tenant ? `?tenant=${encodeURIComponent(query.tenant)}` : '';
  const raw = expectObject(await sendSameOrigin('GET', `/auth/browser/session${qs}`, 200, { signal }), 200);
  if (!Array.isArray(raw.sessions) || !raw.sessions.every(isBrowserSessionViewRecord)) {
    malformed(200);
  }
  return raw as unknown as BrowserSessionsResponse;
}

/** `POST /auth/browser/login` (200). */
export async function postBrowserLogin(
  body: BrowserLoginRequest,
  signal?: AbortSignal,
): Promise<BrowserLoginResponse> {
  return decodeBrowserLogin(await sendSameOrigin('POST', '/auth/browser/login', 200, { body, signal }), 200);
}

/** `POST /auth/browser/logout` (204). */
export async function postBrowserLogout(
  body: BrowserLogoutRequest,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/logout', 204, { body, signal, expectEmpty: true });
}

/** `POST /auth/browser/password/login` (200). */
export async function postPasswordLogin(
  body: PasswordLoginRequest,
  signal?: AbortSignal,
): Promise<BrowserSessionView> {
  return decodeBrowserSessionView(
    await sendSameOrigin('POST', '/auth/browser/password/login', 200, { body, signal }),
    200,
  );
}

/** `POST /auth/browser/password/signup` (201). */
export async function postPasswordSignup(
  body: PasswordSignupRequest,
  signal?: AbortSignal,
): Promise<BrowserSessionView> {
  return decodeBrowserSessionView(
    await sendSameOrigin('POST', '/auth/browser/password/signup', 201, { body, signal }),
    201,
  );
}

/** `POST /auth/browser/password/change` (204). */
export async function postPasswordChange(
  body: PasswordChangeRequest,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/password/change', 204, { body, signal, expectEmpty: true });
}

/** `POST /auth/browser/password/reset/request` (202). */
export async function postPasswordResetRequest(
  body: PasswordResetCodeRequest,
  signal?: AbortSignal,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/password/reset/request', 202, { body, signal }),
    202,
  );
}

/** `POST /auth/browser/password/reset` (204). */
export async function postPasswordReset(
  body: PasswordResetRequest,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/password/reset', 204, { body, signal, expectEmpty: true });
}

/** `POST /auth/signup` with `method: "email"` (202). */
export async function postEmailSignupBegin(
  body: SignupBeginRequestEmail,
  signal?: AbortSignal,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(await sendSameOrigin('POST', '/auth/signup', 202, { body, signal }), 202);
}

/** `POST /auth/signup` with `method: "social"` (200). */
export async function postSocialSignupBegin(
  body: SignupBeginRequestSocial,
  signal?: AbortSignal,
): Promise<BrowserLoginResponse> {
  return decodeBrowserLogin(await sendSameOrigin('POST', '/auth/signup', 200, { body, signal }), 200);
}

/** `POST /auth/signup/verify` (200). */
export async function postSignupVerify(
  body: SignupVerifyRequest,
  signal?: AbortSignal,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(await sendSameOrigin('POST', '/auth/signup/verify', 200, { body, signal }), 200);
}

/** `GET /auth/signup/proof` (200). */
export async function getSignupProof(signal?: AbortSignal): Promise<SignupProofResponse> {
  const raw = expectObject(await sendSameOrigin('GET', '/auth/signup/proof', 200, { signal }), 200);
  if (typeof raw.method !== 'string') malformed(200);
  return raw as unknown as SignupProofResponse;
}

/** `POST /auth/signup/complete` (200). */
export async function postSignupComplete(
  body: SignupCompleteRequest,
  signal?: AbortSignal,
): Promise<SignupCompleteResponse> {
  const raw = expectObject(await sendSameOrigin('POST', '/auth/signup/complete', 200, { body, signal }), 200);
  if (typeof raw.tenant !== 'string') malformed(200);
  return raw as unknown as SignupCompleteResponse;
}

/** `POST /auth/browser/workspaces/request` (202). */
export async function postDiscoveryRequest(
  body: DiscoveryRequest,
  signal?: AbortSignal,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/workspaces/request', 202, { body, signal }),
    202,
  );
}

/** `POST /auth/browser/workspaces/verify` (200). */
export async function postDiscoveryVerify(
  body: DiscoveryVerifyRequest,
  signal?: AbortSignal,
): Promise<DiscoveryPage> {
  return decodeDiscoveryPage(
    await sendSameOrigin('POST', '/auth/browser/workspaces/verify', 200, { body, signal }),
    200,
  );
}

/** `GET /auth/browser/workspaces?cursor=...` (200). */
export async function getDiscoveryPage(
  query: DiscoveryQuery,
  signal?: AbortSignal,
): Promise<DiscoveryPage> {
  const qs = query.cursor ? `?cursor=${encodeURIComponent(query.cursor)}` : '';
  return decodeDiscoveryPage(
    await sendSameOrigin('GET', `/auth/browser/workspaces${qs}`, 200, { signal }),
    200,
  );
}

/** `POST /auth/browser/email/request` (202). */
export async function postContactRequest(
  body: ContactRequest,
  signal?: AbortSignal,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/email/request', 202, { body, signal }),
    202,
  );
}

/** `POST /auth/browser/email/verify` (204). */
export async function postContactVerify(
  body: ContactVerifyRequest,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/email/verify', 204, { body, signal, expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/principals/me` (200). */
export async function getCurrentUserProfile(
  tenantKey: string,
  signal?: AbortSignal,
): Promise<CurrentUserProfile> {
  const raw = expectObject(
    await sendSameOrigin('GET', `/v1/tenants/${encodeURIComponent(tenantKey)}/principals/me`, 200, {
      signal,
    }),
    200,
  );
  if (
    typeof raw.principal_id !== 'string' ||
    typeof raw.authentication !== 'string' ||
    !isOptionalStringArray(raw.permissions)
  ) {
    malformed(200);
  }
  return raw as unknown as CurrentUserProfile;
}

/** `GET /v1/tenants/{tenantKey}/principals/{principalId}/credentials?...` (200). */
export async function listPrincipalCredentials(
  tenantKey: string,
  principalId: string,
  query: CredentialListQuery,
  signal?: AbortSignal,
): Promise<CredentialListResponse> {
  const path = `/v1/tenants/${encodeURIComponent(tenantKey)}${credentialsPath(principalId, query)}`;
  const raw = expectObject(await sendSameOrigin('GET', path, 200, { signal }), 200);
  if (!Array.isArray(raw.credentials) || !raw.credentials.every(isCredentialSummaryRecord)) {
    malformed(200);
  }
  return raw as unknown as CredentialListResponse;
}

/** `POST /v1/tenants/{tenantKey}/principals/{principalId}/credentials` (200). */
export async function postCreateUserCredential(
  tenantKey: string,
  principalId: string,
  body: CreateUserCredentialRequest,
  signal?: AbortSignal,
): Promise<IssuedCredential> {
  const path = `/v1/tenants/${encodeURIComponent(tenantKey)}${principalCredentialsBasePath(principalId)}`;
  const raw = expectObject(await sendSameOrigin('POST', path, 200, { body, signal }), 200);
  if (
    typeof raw.id !== 'string' ||
    typeof raw.credential !== 'string' ||
    !isOptionalStringArray(raw.permission_ceiling)
  ) {
    malformed(200);
  }
  return raw as unknown as IssuedCredential;
}

/** `DELETE /v1/tenants/{tenantKey}/principals/{principalId}/credentials/{credentialId}` (204). */
export async function deleteUserCredential(
  tenantKey: string,
  principalId: string,
  credentialId: string,
  signal?: AbortSignal,
): Promise<void> {
  const path = `/v1/tenants/${encodeURIComponent(tenantKey)}${credentialItemPath(principalId, credentialId)}`;
  await sendSameOrigin('DELETE', path, 204, { signal, expectEmpty: true });
}

function tenantApi(tenantKey: string, suffix: string): string {
  return `/v1/tenants/${encodeURIComponent(tenantKey)}${suffix}`;
}

function encodeQuery(entries: readonly [string, string | number | boolean | null | undefined][]): string {
  const params = new URLSearchParams();
  for (const [key, value] of entries) {
    if (value !== undefined && value !== null && value !== '') {
      params.set(key, String(value));
    }
  }
  const qs = params.toString();
  return qs ? `?${qs}` : '';
}

/* ── Verify Search & Progressive Execution Sub-reads ───────────────────── */

/** `POST /v1/tenants/{tenantKey}/verification/search` (200). */
export async function postVerifySearch(
  tenantKey: string,
  body: VerifySearchRequest,
  signal?: AbortSignal,
): Promise<VerifySearchResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/verification/search'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as VerifySearchResponse;
}

/** `POST /v1/tenants/{tenantKey}/verification/summary` (200). */
export async function postVerifySummary(
  tenantKey: string,
  body: VerifySummaryRequest,
  signal?: AbortSignal,
): Promise<VerifySummaryResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/verification/summary'), 200, { body, signal }),
    200,
  );
  if (typeof raw.interval !== 'string') malformed(200);
  return raw as unknown as VerifySummaryResponse;
}

/** `POST /v1/tenants/{tenantKey}/verification/values` (200). */
export async function postVerifyValues(
  tenantKey: string,
  body: VerifyValuesRequest,
  signal?: AbortSignal,
): Promise<VerifyValuesResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/verification/values'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.facets)) malformed(200);
  return raw as unknown as VerifyValuesResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}` (200). */
export async function getExecutionState(
  tenantKey: string,
  executionId: string,
  query: ExecutionInspectionQuery,
  signal?: AbortSignal,
): Promise<VerificationExecutionState> {
  const qs = encodeQuery([['result_id', query.result_id]]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.execution_id !== 'string' || typeof raw.status !== 'string') malformed(200);
  return raw as unknown as VerificationExecutionState;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/details` (200). */
export async function getExecutionDetails(
  tenantKey: string,
  executionId: string,
  query: ExecutionInspectionQuery,
  signal?: AbortSignal,
): Promise<VerificationDetails> {
  const qs = encodeQuery([['result_id', query.result_id]]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/details${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.execution_id !== 'string') malformed(200);
  return raw as unknown as VerificationDetails;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/invocations` (200). */
export async function getExecutionInvocations(
  tenantKey: string,
  executionId: string,
  query: ExecutionPageQuery,
  signal?: AbortSignal,
): Promise<InvocationPage> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/invocations${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as InvocationPage;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/publications` (200). */
export async function getExecutionPublications(
  tenantKey: string,
  executionId: string,
  query: ExecutionPageQuery,
  signal?: AbortSignal,
): Promise<PublicationPage> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/publications${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as PublicationPage;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/inputs/{slot}` (200). */
export async function getExecutionInputSlot(
  tenantKey: string,
  executionId: string,
  slot: string,
  signal?: AbortSignal,
): Promise<ExecutionInputSlotResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(
        tenantKey,
        `/verification/executions/${encodeURIComponent(executionId)}/inputs/${encodeURIComponent(slot)}`,
      ),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.slot !== 'string') malformed(200);
  return raw as unknown as ExecutionInputSlotResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/group-members` (200). */
export async function getExecutionGroupMembers(
  tenantKey: string,
  executionId: string,
  query: ExecutionGroupMembersQuery,
  signal?: AbortSignal,
): Promise<ExecutionGroupMemberPage> {
  const qs = encodeQuery([
    ['slot', query.slot],
    ['offset', query.offset],
    ['limit', query.limit],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/group-members${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ExecutionGroupMemberPage;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/drift` (200). */
export async function getExecutionDrift(
  tenantKey: string,
  executionId: string,
  query: ExecutionDriftQuery,
  signal?: AbortSignal,
): Promise<ExecutionDriftHistoryResponse> {
  const qs = encodeQuery([
    ['requirement', query.requirement],
    ['result_id', query.result_id],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/drift${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (!Array.isArray(raw.history)) malformed(200);
  return raw as unknown as ExecutionDriftHistoryResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/review` (200). */
export async function getExecutionReview(
  tenantKey: string,
  executionId: string,
  signal?: AbortSignal,
): Promise<ExecutionReviewAssociationResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/review`),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.repository !== 'string') malformed(200);
  return raw as unknown as ExecutionReviewAssociationResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/publications/{stepId}/{name}` (200). */
export async function getExecutionPublication(
  tenantKey: string,
  executionId: string,
  stepId: string,
  name: string,
  query: PublicationSelector,
  signal?: AbortSignal,
): Promise<Publication> {
  const qs = encodeQuery([
    ['item_index', query.item_index],
    ['iteration_index', query.iteration_index],
    ['attempt', query.attempt],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(
        tenantKey,
        `/verification/executions/${encodeURIComponent(executionId)}/publications/${encodeURIComponent(stepId)}/${encodeURIComponent(name)}${qs}`,
      ),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.kind !== 'string' || typeof raw.name !== 'string') malformed(200);
  return raw as unknown as Publication;
}

/** `POST /v1/tenants/{tenantKey}/verification/executions/{executionId}/publications/{stepId}/{name}/download` (200). */
export async function postExecutionPublicationDownload(
  tenantKey: string,
  executionId: string,
  stepId: string,
  name: string,
  query: PublicationSelector,
  signal?: AbortSignal,
): Promise<DownloadInitResponse> {
  const qs = encodeQuery([
    ['item_index', query.item_index],
    ['iteration_index', query.iteration_index],
    ['attempt', query.attempt],
    ['path', query.path],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'POST',
      tenantApi(
        tenantKey,
        `/verification/executions/${encodeURIComponent(executionId)}/publications/${encodeURIComponent(stepId)}/${encodeURIComponent(name)}/download${qs}`,
      ),
      200,
      { signal },
    ),
    200,
  );
  if (!raw.plan || typeof raw.plan !== 'object') malformed(200);
  return raw as unknown as DownloadInitResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/feedback` (200). */
export async function getExecutionFeedback(
  tenantKey: string,
  executionId: string,
  query: FindingFeedbackQuery,
  signal?: AbortSignal,
): Promise<FindingFeedbackPage> {
  const qs = encodeQuery([
    ['step', query.step],
    ['item', query.item],
    ['finding', query.finding],
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/feedback${qs}`),
      200,
      { signal },
    ),
    200,
  );
  if (!Array.isArray(raw.others)) malformed(200);
  return raw as unknown as FindingFeedbackPage;
}

/** `PUT /v1/tenants/{tenantKey}/verification/executions/{executionId}/feedback` (200): the caller's own assessment. */
export async function putExecutionFeedback(
  tenantKey: string,
  executionId: string,
  body: SaveFindingFeedbackRequest,
): Promise<FindingFeedback> {
  const raw = expectObject(
    await sendSameOrigin(
      'PUT',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/feedback`),
      200,
      { body },
    ),
    200,
  );
  if (typeof raw.revision !== 'number') malformed(200);
  return raw as unknown as FindingFeedback;
}

/** `POST /v1/tenants/{tenantKey}/verification/reviews/search` (200): one page of pull request reviews, newest first. */
export async function postReviewSearch(
  tenantKey: string,
  body: SearchPullRequestReviewsRequest,
  signal?: AbortSignal,
): Promise<SearchPullRequestReviewsResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/verification/reviews/search'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as SearchPullRequestReviewsResponse;
}

/** `POST /v1/tenants/{tenantKey}/verification/reviews/members` (200): one page of one exact review's Verifiers. */
export async function postReviewMembers(
  tenantKey: string,
  body: PullRequestReviewMembersRequest,
  signal?: AbortSignal,
): Promise<PullRequestReviewMembersResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/verification/reviews/members'), 200, { body, signal }),
    200,
  );
  if (!isRecord(raw.review) || !Array.isArray(raw.items)) malformed(200);
  return raw as unknown as PullRequestReviewMembersResponse;
}

/** `GET /v1/tenants/{tenantKey}/integrations/github` (200). */
export async function getGithubConnection(tenantKey: string, signal?: AbortSignal): Promise<GithubConnectionView> {
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, '/integrations/github'), 200, { signal }),
    200,
  );
  if (typeof raw.state !== 'string' || !isRecord(raw.app) || !Array.isArray(raw.repositories)) malformed(200);
  return raw as unknown as GithubConnectionView;
}

/** `POST /v1/tenants/{tenantKey}/integrations/github/connect` (201): where GitHub continues the installation. */
export async function postGithubConnect(tenantKey: string): Promise<GithubConnectResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/integrations/github/connect'), 201, { body: {} }), 201);
  if (typeof raw.authorization_url !== 'string' || !URL.canParse(raw.authorization_url)) malformed(201);
  return raw as unknown as GithubConnectResponse;
}

/** `DELETE /v1/tenants/{tenantKey}/integrations/github` (200): releases the installation and answers with the connection left. */
export async function deleteGithubConnection(tenantKey: string): Promise<GithubConnectionView> {
  const raw = expectObject(await sendSameOrigin('DELETE', tenantApi(tenantKey, '/integrations/github'), 200), 200);
  if (typeof raw.state !== 'string') malformed(200);
  return raw as unknown as GithubConnectionView;
}

/** `GET /v1/tenants/{tenantKey}/cards/repositories` (200): declared and reachable repositories with their readiness. */
export async function listRepositories(
  tenantKey: string,
  query: ListRepositoriesRequest,
  signal?: AbortSignal,
): Promise<ListRepositoriesResponse> {
  const qs = encodeQuery([
    ['query', query.query],
    ['show', query.show],
    ['repository_id', query.repository_id],
    ['reachable', query.reachable],
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/cards/repositories${qs}`), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.items) || typeof raw.total !== 'number') malformed(200);
  return raw as unknown as ListRepositoriesResponse;
}

/** `GET /v1/tenants/{tenantKey}/verification/executions/{executionId}/publications/{stepId}/{name}/text` (200). */
export async function getExecutionPublicationText(
  tenantKey: string,
  executionId: string,
  stepId: string,
  name: string,
  query: PublicationSelector,
  signal?: AbortSignal,
): Promise<ExecutionPublicationTextResponse> {
  const qs = encodeQuery([
    ['item_index', query.item_index],
    ['iteration_index', query.iteration_index],
    ['attempt', query.attempt],
    ['path', query.path],
  ]);
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(
        tenantKey,
        `/verification/executions/${encodeURIComponent(executionId)}/publications/${encodeURIComponent(stepId)}/${encodeURIComponent(name)}/text${qs}`,
      ),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.text !== 'string') malformed(200);
  return raw as unknown as ExecutionPublicationTextResponse;
}

/** `POST /v1/tenants/{tenantKey}/verification/executions/{executionId}/cancel` (200). */
export async function postCancelExecution(
  tenantKey: string,
  executionId: string,
  signal?: AbortSignal,
): Promise<CancelExecutionResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'POST',
      tenantApi(tenantKey, `/verification/executions/${encodeURIComponent(executionId)}/cancel`),
      200,
      { signal },
    ),
    200,
  );
  if (typeof raw.status !== 'string') malformed(200);
  return raw as unknown as CancelExecutionResponse;
}

/** `POST /v1/tenants/{tenantKey}/verification/executions/{executionId}/approvals/{approvalId}` (200). */
export async function postDecideApproval(
  tenantKey: string,
  executionId: string,
  approvalId: string,
  body: DecideApprovalRequest,
  signal?: AbortSignal,
): Promise<ApprovalReceipt> {
  const raw = expectObject(
    await sendSameOrigin(
      'POST',
      tenantApi(
        tenantKey,
        `/verification/executions/${encodeURIComponent(executionId)}/approvals/${encodeURIComponent(approvalId)}`,
      ),
      200,
      { body, signal },
    ),
    200,
  );
  if (typeof raw.status !== 'string') malformed(200);
  return raw as unknown as ApprovalReceipt;
}

/* ── Observe, Trace Detail, Browser RUM, and Home Services ─────────────── */

/** `POST /v1/tenants/{tenantKey}/observe/overview/section` (200). */
export async function postObserveOverviewSection(
  tenantKey: string,
  request: ObserveOverviewSectionRequest,
  signal?: AbortSignal,
): Promise<ObserveOverviewSectionResponse> {
  const body: ObserveOverviewSectionRequest = {
    from: request.from,
    to: request.to,
    section: request.section,
    filters: {
      services: request.filters?.services ?? [],
      environments: request.filters?.environments ?? [],
    },
  };
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/overview/section'), 200, { body, signal }),
    200,
  );
  if (typeof raw.section !== 'string') malformed(200);
  return raw as unknown as ObserveOverviewSectionResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/overview/selectors` (200). */
export async function postObserveOverviewSelectors(
  tenantKey: string,
  body: ObserveOverviewSelectorsRequest,
  signal?: AbortSignal,
): Promise<ObserveOverviewSelectorsResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/overview/selectors'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.services) || !Array.isArray(raw.environments)) malformed(200);
  return raw as unknown as ObserveOverviewSelectorsResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/logs/search` (200). */
export async function postObserveLogsSearch(
  tenantKey: string,
  body: ObserveLogsSearchRequest,
  signal?: AbortSignal,
): Promise<ObserveLogsSearchResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/logs/search'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ObserveLogsSearchResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/logs/timeline` (200). */
export async function postObserveLogsTimeline(
  tenantKey: string,
  body: ObserveLogsTimelineRequest,
  signal?: AbortSignal,
): Promise<ObserveLogsTimelineResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/logs/timeline'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.buckets)) malformed(200);
  return raw as unknown as ObserveLogsTimelineResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/logs/detail` (200). */
export async function postObserveLogDetail(
  tenantKey: string,
  body: ObserveLogDetailRequest,
  signal?: AbortSignal,
): Promise<ObserveLogDetailResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/logs/detail'), 200, { body, signal }),
    200,
  );
  if (!isRecord(raw.row)) malformed(200);
  return raw as unknown as ObserveLogDetailResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/traces/search` (200). */
export async function postObserveTracesSearch(
  tenantKey: string,
  body: ObserveTracesSearchRequest,
  signal?: AbortSignal,
): Promise<ObserveTracesSearchResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/traces/search'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ObserveTracesSearchResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/spans/search` (200). */
export async function postObserveSpansSearch(
  tenantKey: string,
  body: ObserveSpansSearchRequest,
  signal?: AbortSignal,
): Promise<ObserveSpansSearchResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/spans/search'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ObserveSpansSearchResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/traces/summary` (200). */
export async function postObserveTracesSummary(
  tenantKey: string,
  body: ObserveTracesSummaryRequest,
  signal?: AbortSignal,
): Promise<ObserveTracesSummaryResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/traces/summary'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.buckets)) malformed(200);
  return raw as unknown as ObserveTracesSummaryResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/values` (200). */
export async function postObserveValues(
  tenantKey: string,
  body: ObserveFacetValuesRequest,
  signal?: AbortSignal,
): Promise<ObserveFacetValuesResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/values'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.facets)) malformed(200);
  return raw as unknown as ObserveFacetValuesResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/attributes` (200). */
export async function postObserveAttributeKeys(
  tenantKey: string,
  body: ObserveAttributeKeysRequest,
  signal?: AbortSignal,
): Promise<ObserveAttributeKeysResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/attributes'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.keys)) malformed(200);
  return raw as unknown as ObserveAttributeKeysResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/metrics/names` (200). */
export async function postObserveMetricNames(
  tenantKey: string,
  body: ObserveMetricNamesRequest,
  signal?: AbortSignal,
): Promise<ObserveMetricNamesResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/metrics/names'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ObserveMetricNamesResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/metrics/points` (200). */
export async function postObserveMetricPoints(
  tenantKey: string,
  body: ObserveMetricPointsRequest,
  signal?: AbortSignal,
): Promise<ObserveMetricPointsResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/metrics/points'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ObserveMetricPointsResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/metrics/series` (200). */
export async function postObserveMetricSeries(
  tenantKey: string,
  body: ObserveMetricSeriesRequest,
  signal?: AbortSignal,
): Promise<ObserveMetricSeriesResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/metrics/series'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.series)) malformed(200);
  return raw as unknown as ObserveMetricSeriesResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/metrics/group-keys` (200). */
export async function postObserveMetricGroupKeys(
  tenantKey: string,
  body: ObserveMetricGroupKeysRequest,
  signal?: AbortSignal,
): Promise<ObserveMetricGroupKeysResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/observe/metrics/group-keys'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.keys)) malformed(200);
  return raw as unknown as ObserveMetricGroupKeysResponse;
}

/** `POST /v1/tenants/{tenantKey}/observe/traces/{traceId}/spans` (200). */
export async function postTraceSpansPage(
  tenantKey: string,
  traceId: string,
  body: TraceSpansPageRequest,
  signal?: AbortSignal,
): Promise<TraceSpansPageResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'POST',
      tenantApi(tenantKey, `/observe/traces/${encodeURIComponent(traceId)}/spans`),
      200,
      { body, signal },
    ),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as TraceSpansPageResponse;
}

/** `GET /v1/tenants/{tenantKey}/observe/traces/{traceId}/spans/{spanId}` (200). */
export async function getTraceSpanDetail(
  tenantKey: string,
  traceId: string,
  spanId: string,
  signal?: AbortSignal,
): Promise<TraceSpanDetailResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(
        tenantKey,
        `/observe/traces/${encodeURIComponent(traceId)}/spans/${encodeURIComponent(spanId)}`,
      ),
      200,
      { signal },
    ),
    200,
  );
  if (!isRecord(raw.summary)) malformed(200);
  return raw as unknown as TraceSpanDetailResponse;
}

/** `GET /v1/tenants/{tenantKey}/rum/explorer` (200). */
export async function getRumExplorer(
  tenantKey: string,
  query: RumExplorerQuery,
  signal?: AbortSignal,
): Promise<RumExplorer> {
  const qs = encodeQuery([
    ['app', query.app],
    ['applications', query.applications],
    ['tab', query.tab],
    ['from', query.from],
    ['to', query.to],
    ['session', query.session],
    ['error', query.error],
    ['error_type', query.error_type],
    ['message', query.message],
    ['page', query.page],
    ['cursor', query.cursor],
    ['occurrence_cursor', query.occurrence_cursor],
    ['event_cursor', query.event_cursor],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/rum/explorer${qs}`), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.problems)) malformed(200);
  return raw as unknown as RumExplorer;
}

/** `POST /v1/tenants/{tenantKey}/analytics/home/services` (200). */
export async function postHomeServices(
  tenantKey: string,
  body: HomeServicesRequest,
  signal?: AbortSignal,
): Promise<HomeServicesResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/analytics/home/services'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.services)) malformed(200);
  return raw as unknown as HomeServicesResponse;
}

/* ── Home Selection, Saved Analytics, Dashboards, Bifrost, Cards, Short Links */

/** `GET /v1/tenants/{tenantKey}/analytics/home` (200). */
export async function getAnalyticsHome(tenantKey: string, signal?: AbortSignal): Promise<AnalyticsHome> {
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, '/analytics/home'), 200, { signal }),
    200,
  );
  return raw as unknown as AnalyticsHome;
}

/** `PUT /v1/tenants/{tenantKey}/analytics/home` (204). */
export async function putAnalyticsHome(
  tenantKey: string,
  body: SelectAnalyticsHomeRequest,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('PUT', tenantApi(tenantKey, '/analytics/home'), 204, { body, signal, expectEmpty: true });
}

/** `DELETE /v1/tenants/{tenantKey}/analytics/home` (204). */
export async function deleteAnalyticsHome(
  tenantKey: string,
  signal?: AbortSignal,
): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, '/analytics/home'), 204, { signal, expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/usage` (200). */
export async function getUsage(tenantKey: string, query: UsageQuery, signal?: AbortSignal): Promise<UsageReport> {
  const qs = encodeQuery([
    ['from', query.from],
    ['to', query.to],
    ['granularity', query.granularity],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/usage${qs}`), 200, { signal, exactIntegers: true }), 200);
  return raw as unknown as UsageReport;
}

/** `GET /v1/tenants/{tenantKey}/usage/summary` (200). */
export async function getUsageSummary(tenantKey: string, signal?: AbortSignal): Promise<UsageSummary> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/usage/summary'), 200, { signal, exactIntegers: true }), 200);
  return raw as unknown as UsageSummary;
}

/** `GET /v1/tenants/{tenantKey}/storage/objects` (200). */
export async function listStoredObjects(tenantKey: string, query: StoredObjectQuery, signal?: AbortSignal): Promise<StoredObjectPage> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/storage/objects${qs}`), 200, { signal, exactIntegers: true }), 200);
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as StoredObjectPage;
}

/** `DELETE /v1/tenants/{tenantKey}/storage/files/{uploadId}` (204). */
export async function deleteStoredFile(tenantKey: string, uploadId: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/storage/files/${encodeURIComponent(uploadId)}`), 204, { expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/tenant/subscription` (200): only where the session says the deployment sells plans. */
export async function getSubscription(tenantKey: string, signal?: AbortSignal): Promise<SubscriptionStatus> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/tenant/subscription'), 200, { signal }), 200);
  if (!Array.isArray(raw.offers)) malformed(200);
  return raw as unknown as SubscriptionStatus;
}

/** `POST /v1/tenants/{tenantKey}/tenant/subscription` (201): the same request again continues the same change. */
export async function postSubscription(tenantKey: string, body: ChangeSubscriptionRequest): Promise<ChangeSubscriptionResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/tenant/subscription'), 201, { body }), 201);
  if (raw.checkout === undefined) malformed(201);
  return raw as unknown as ChangeSubscriptionResponse;
}

/** `POST /v1/tenants/{tenantKey}/tenant/subscription/portal` (201): a short-lived page to pay an outstanding invoice on. */
export async function postBillingPortal(tenantKey: string): Promise<BillingPortalResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/tenant/subscription/portal'), 201), 201);
  if (typeof raw.url !== 'string') malformed(201);
  return raw as unknown as BillingPortalResponse;
}

/** `DELETE /v1/tenants/{tenantKey}/tenant/subscription/scheduled/{schedule_id}` (204): keeps the current plan past the end of its cycle, unless the scheduled change is no longer that one. */
export async function deleteScheduledSubscription(tenantKey: string, scheduleId: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/tenant/subscription/scheduled/${encodeURIComponent(scheduleId)}`), 204, { expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/tenant/deletion` (200): administrators only, also while the workspace is being deleted. */
export async function getWorkspaceDeletion(tenantKey: string, signal?: AbortSignal): Promise<WorkspaceDeletionStatus> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/tenant/deletion'), 200, { signal }), 200);
  if (typeof raw.workspace_name !== 'string') malformed(200);
  return raw as unknown as WorkspaceDeletionStatus;
}

/** `POST /v1/tenants/{tenantKey}/tenant/deletion` (201): stops the workspace at once and starts its recovery. */
export async function postWorkspaceDeletion(tenantKey: string, body: RequestWorkspaceDeletion): Promise<WorkspaceDeletionStatus> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/tenant/deletion'), 201, { body }), 201);
  return raw as unknown as WorkspaceDeletionStatus;
}

/** `POST /v1/tenants/{tenantKey}/tenant/deletion/restore` (200): undoes the deletion while its recovery lasts. */
export async function postWorkspaceRestore(tenantKey: string): Promise<WorkspaceDeletionStatus> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/tenant/deletion/restore'), 200), 200);
  return raw as unknown as WorkspaceDeletionStatus;
}

/** `GET /v1/tenants/{tenantKey}/analytics/assets` (200). */
export async function listAnalyticsAssets(
  tenantKey: string,
  query: ListAnalyticsAssetsQuery,
  signal?: AbortSignal,
): Promise<AnalyticsAssetList> {
  const qs = encodeQuery([
    ['kind', query.kind],
    ['service_family', query.service_family],
    ['include_archived', query.include_archived],
    ['after', query.after],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/analytics/assets${qs}`), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.assets)) malformed(200);
  return raw as unknown as AnalyticsAssetList;
}

/** `GET /v1/tenants/{tenantKey}/analytics/assets/{id}[/revisions/{revision}]` (200). */
export async function getAnalyticsAsset(
  tenantKey: string,
  id: string,
  revision?: number | null,
  signal?: AbortSignal,
): Promise<AnalyticsAsset> {
  const path =
    revision !== undefined && revision !== null
      ? `/analytics/assets/${encodeURIComponent(id)}/revisions/${encodeURIComponent(String(revision))}`
      : `/analytics/assets/${encodeURIComponent(id)}`;
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, path), 200, {
      signal,
    }),
    200,
  );
  if (!isRecord(raw.summary)) malformed(200);
  return raw as unknown as AnalyticsAsset;
}

/** `POST /v1/tenants/{tenantKey}/analytics/assets` (200). */
export async function postCreateAnalyticsAsset(
  tenantKey: string,
  body: CreateAnalyticsAssetRequest,
  signal?: AbortSignal,
): Promise<AnalyticsAsset> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/analytics/assets'), 200, { body, signal }),
    200,
  );
  if (!isRecord(raw.summary)) malformed(200);
  return raw as unknown as AnalyticsAsset;
}

/** `PUT /v1/tenants/{tenantKey}/analytics/assets/{id}` (200). */
export async function putUpdateAnalyticsAsset(
  tenantKey: string,
  id: string,
  body: UpdateAnalyticsAssetRequest,
  signal?: AbortSignal,
): Promise<AnalyticsAsset> {
  const raw = expectObject(
    await sendSameOrigin('PUT', tenantApi(tenantKey, `/analytics/assets/${encodeURIComponent(id)}`), 200, {
      body,
      signal,
    }),
    200,
  );
  if (!isRecord(raw.summary)) malformed(200);
  return raw as unknown as AnalyticsAsset;
}

/** `POST /v1/tenants/{tenantKey}/analytics/execute` (200). */
export async function postExecuteAnalytics(
  tenantKey: string,
  body: ExecuteAnalyticsRequest,
  signal?: AbortSignal,
): Promise<AnalyticsExecution> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/analytics/execute'), 200, { body, signal }),
    200,
  );
  if (!isRecord(raw.outcome)) malformed(200);
  return raw as unknown as AnalyticsExecution;
}

/** `POST /v1/tenants/{tenantKey}/analytics/dashboards/{id}/execute` (200). */
export async function postExecuteDashboard(
  tenantKey: string,
  id: string,
  body: ExecuteDashboardRequest,
  signal?: AbortSignal,
): Promise<DashboardExecution> {
  const raw = expectObject(
    await sendSameOrigin(
      'POST',
      tenantApi(tenantKey, `/analytics/dashboards/${encodeURIComponent(id)}/execute`),
      200,
      { body, signal },
    ),
    200,
  );
  if (!Array.isArray(raw.panels)) malformed(200);
  return raw as unknown as DashboardExecution;
}

/** `POST /v1/tenants/{tenantKey}/analytics/dashboards/execute` (200). */
export async function postExecuteDashboardDefinition(
  tenantKey: string,
  body: ExecuteDashboardDefinitionRequest,
  signal?: AbortSignal,
): Promise<DashboardExecution> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/analytics/dashboards/execute'), 200, {
      body,
      signal,
    }),
    200,
  );
  if (!Array.isArray(raw.panels)) malformed(200);
  return raw as unknown as DashboardExecution;
}

/**
 * `GET /v1/tenants/{tenantKey}/bifrost/tables` (200). `prefix` and `after` are
 * fully-qualified names; the next page starts after this one's last table.
 */
export async function listBifrostTables(
  tenantKey: string,
  prefix: string,
  after: string,
  limit: number,
  signal?: AbortSignal,
): Promise<BifrostTableEntry[]> {
  const qs = encodeQuery([
    ['prefix', prefix],
    ['after', after],
    ['limit', limit],
  ]);
  const raw = await sendSameOrigin('GET', tenantApi(tenantKey, `/bifrost/tables${qs}`), 200, { signal });
  if (!Array.isArray(raw)) malformed(200);
  return raw as unknown as BifrostTableEntry[];
}

/** `GET /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}` (200). */
export async function describeBifrostTable(
  tenantKey: string,
  namespace: string,
  name: string,
  signal?: AbortSignal,
): Promise<BifrostTableDescription> {
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/bifrost/tables/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`),
      200,
      { signal },
    ),
    200,
  );
  if (!isRecord(raw.entry) || !Array.isArray(raw.user_fields) || !Array.isArray(raw.envelope_fields)) malformed(200);
  return raw as unknown as BifrostTableDescription;
}

/** The spec of a fetched `Card` when it is of `kind`, narrowed inside the single HTTP decode boundary. */
export function narrowSpec(card: GetCardResponse['card'], kind: 'Agent'): AgentSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Artifact'): ArtifactSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Data'): DataSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Experiment'): ExperimentSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Mcp'): McpSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Model'): ModelSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Prompt'): PromptSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Repository'): RepositorySpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Service'): ServiceSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: 'Verifier'): VerifierSpec | null;
export function narrowSpec(card: GetCardResponse['card'], kind: CardKind): Spec | null {
  return card.kind === kind ? card.spec : null;
}

const SEVERITIES: readonly unknown[] = ['critical', 'high', 'medium', 'low'] satisfies Severity[];
const CONFIDENCES: readonly unknown[] = ['high', 'medium', 'low'] satisfies Confidence[];

const MAX_U32 = 0xffff_ffff;
const COMMIT_ID = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/;

/** An object with exactly the members of `T`: report objects are closed and omit nothing. */
function isClosed<T>(value: unknown, members: readonly (keyof T & string)[]): value is Record<keyof T, unknown> {
  return (
    isRecord(value) &&
    Object.keys(value).length === members.length &&
    members.every((name) => Object.hasOwn(value, name))
  );
}

function isLineNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 1 && value <= MAX_U32;
}

/** A canonical repository-relative path: no backslash and no empty or dot segment. */
function isCanonicalPath(value: unknown): boolean {
  return (
    typeof value === 'string' &&
    !value.includes('\\') &&
    value.split('/').every((segment) => segment !== '' && segment !== '.' && segment !== '..')
  );
}

function isSourceAnchor(value: unknown): boolean {
  return (
    isClosed<SourceAnchor>(value, ['path', 'commit', 'start_line', 'end_line']) &&
    isCanonicalPath(value.path) &&
    typeof value.commit === 'string' &&
    COMMIT_ID.test(value.commit) &&
    isLineNumber(value.start_line) &&
    isLineNumber(value.end_line) &&
    value.end_line >= value.start_line
  );
}

function isSuggestedEdit(value: unknown): boolean {
  return (
    isClosed<SuggestedEdit>(value, ['location', 'replacement']) &&
    isSourceAnchor(value.location) &&
    typeof value.replacement === 'string'
  );
}

function isRemediation(value: unknown): boolean {
  return (
    isClosed<Remediation>(value, ['explanation', 'suggested_edit']) &&
    typeof value.explanation === 'string' &&
    (value.suggested_edit === null || isSuggestedEdit(value.suggested_edit))
  );
}

function isFinding(value: unknown): value is Finding {
  return (
    isClosed<Finding>(value, [
      'id',
      'severity',
      'confidence',
      'title',
      'explanation',
      'locations',
      'evidence',
      'remediation',
    ]) &&
    typeof value.id === 'string' &&
    value.id !== '' &&
    typeof value.title === 'string' &&
    typeof value.explanation === 'string' &&
    SEVERITIES.includes(value.severity) &&
    CONFIDENCES.includes(value.confidence) &&
    Array.isArray(value.locations) &&
    value.locations.every(isSourceAnchor) &&
    Array.isArray(value.evidence) &&
    value.evidence.every(isSourceAnchor) &&
    (value.remediation === null || isRemediation(value.remediation))
  );
}

/**
 * Narrow a recorded step output to a `CodeReviewReport` that satisfies the
 * server's report contract; any other output is `null`.
 */
export function narrowCodeReviewReport(output: JsonValue | undefined): CodeReviewReport | null {
  if (
    !isClosed<CodeReviewReport>(output, ['format', 'version', 'summary', 'coverage', 'findings']) ||
    output.format !== 'code_review' ||
    output.version !== 1 ||
    typeof output.summary !== 'string' ||
    !isClosed<Coverage>(output.coverage, ['complete', 'limitations']) ||
    typeof output.coverage.complete !== 'boolean' ||
    !isStringArray(output.coverage.limitations) ||
    !Array.isArray(output.findings) ||
    !output.findings.every(isFinding) ||
    new Set(output.findings.map((finding) => finding.id)).size !== output.findings.length
  ) {
    return null;
  }
  return output as unknown as CodeReviewReport;
}

/** `GET /v1/tenants/{tenantKey}/cards/by-uid/{kind}/{cardUid}` (200). */
export async function getCardByUid(
  tenantKey: string,
  kind: string,
  cardUid: string,
  signal?: AbortSignal,
): Promise<GetCardResponse> {
  const raw = expectObject(
    await sendSameOrigin(
      'GET',
      tenantApi(tenantKey, `/cards/by-uid/${encodeURIComponent(kind)}/${encodeURIComponent(cardUid)}`),
      200,
      { signal },
    ),
    200,
  );
  if (!isRecord(raw.card)) malformed(200);
  return raw as unknown as GetCardResponse;
}

/** `GET /v1/tenants/{tenantKey}/cards/inventory` (200). */
export async function getCardInventory(
  tenantKey: string,
  signal?: AbortSignal,
): Promise<CardInventoryResponse> {
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, '/cards/inventory'), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.counts) || !Array.isArray(raw.recent)) malformed(200);
  return raw as unknown as CardInventoryResponse;
}

/** `GET /v1/tenants/{tenantKey}/cards/by-ref` (200): the version named exactly, prereleases included. */
export async function getCardByRef(
  tenantKey: string,
  kind: CardKind,
  name: string,
  version: string,
  signal?: AbortSignal,
): Promise<GetCardResponse> {
  const qs = encodeQuery([
    ['kind', kind],
    ['name', name],
    ['version', version],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/cards/by-ref${qs}`), 200, { signal }),
    200,
  );
  if (!isRecord(raw.card)) malformed(200);
  return raw as unknown as GetCardResponse;
}

/** `GET /v1/tenants/{tenantKey}/cards` (200). */
export async function listCards(
  tenantKey: string,
  query: ListCardsRequest,
  signal?: AbortSignal,
): Promise<ListCardsResponse> {
  const qs = encodeQuery([
    ['kind', query.kind],
    ['name', query.name],
    ['status', query.status],
    ['filter', query.filter],
    ['include_prerelease', query.include_prerelease],
    ['order', query.order],
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/cards${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as ListCardsResponse;
}

/** `POST /v1/tenants/{tenantKey}/cards/related` (200): one page of at most 50 related Cards. */
export async function postRelatedCards(
  tenantKey: string,
  body: RelatedCardsRequest,
  signal?: AbortSignal,
): Promise<RelatedCardsResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/cards/related'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as RelatedCardsResponse;
}

/** `GET /v1/tenants/{tenantKey}/cards/{cardUid}/artifacts` (200): the stored files of one Card version. */
export async function listCardFiles(
  tenantKey: string,
  cardUid: string,
  signal?: AbortSignal,
): Promise<ArtifactInventoryResponse> {
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/cards/${encodeURIComponent(cardUid)}/artifacts`), 200, {
      signal,
    }),
    200,
  );
  if (!Array.isArray(raw.artifacts)) malformed(200);
  return raw as unknown as ArtifactInventoryResponse;
}

/** `POST /v1/tenants/{tenantKey}/cards/preview` (200). Content is null, with limitations, for a file it cannot show. */
export async function postCardFilePreview(
  tenantKey: string,
  body: CardFilePreviewRequest,
  signal?: AbortSignal,
): Promise<CardFilePreview> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/cards/preview'), 200, { body, signal }),
    200,
  );
  if (typeof raw.sha256 !== 'string' || !Array.isArray(raw.limitations)) malformed(200);
  return raw as unknown as CardFilePreview;
}

/** `POST /v1/tenants/{tenantKey}/cards/download/init` (200): a short-lived URL for one stored file. */
export async function postCardFileDownload(
  tenantKey: string,
  cardUid: string,
  relativePath: string,
): Promise<DownloadInitResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/cards/download/init'), 200, {
      body: { card_uid: cardUid, relative_path: relativePath },
    }),
    200,
  );
  if (!isRecord(raw.plan) || typeof raw.plan.get_url !== 'string') malformed(200);
  return raw as unknown as DownloadInitResponse;
}

/* ── Experiment Runs ───────────────────────────────────────────────────── */

/** One read under `/experiments/runs`. Parameters and steps are 64-bit integers, so they are decoded exactly. */
async function readRuns<T>(
  tenantKey: string,
  suffix: string,
  /** The member the answer must hold as a list. */
  list: string | null,
  body: unknown,
  signal?: AbortSignal,
): Promise<T> {
  const raw = expectObject(
    await sendSameOrigin(body === undefined ? 'GET' : 'POST', tenantApi(tenantKey, `/experiments/runs${suffix}`), 200, {
      body,
      signal,
      exactIntegers: true,
    }),
    200,
  );
  if (list !== null && !Array.isArray(raw[list])) malformed(200);
  return raw as unknown as T;
}

const runPath = (runId: string) => `/${encodeURIComponent(runId)}`;

/** `POST /v1/tenants/{tenantKey}/experiments/runs/search` (200): one page of Runs with their latest metrics. */
export const postRunSearch = (tenantKey: string, body: RunQuery, signal?: AbortSignal) =>
  readRuns<RunSummaryPage>(tenantKey, '/search', 'items', body, signal);

/** `GET /v1/tenants/{tenantKey}/experiments/runs/{runId}` (200). */
export async function getRun(tenantKey: string, runId: string, signal?: AbortSignal): Promise<RunRecord> {
  const run = await readRuns<RunRecord>(tenantKey, runPath(runId), null, undefined, signal);
  if (typeof run.run_id !== 'string') malformed(200);
  return run;
}

/** `POST /v1/tenants/{tenantKey}/experiments/runs/compare` (200): one outcome per Run, in the order asked. */
export const postCompareRuns = (tenantKey: string, body: CompareRunsRequest, signal?: AbortSignal) =>
  readRuns<CompareRunsResponse>(tenantKey, '/compare', 'runs', body, signal);

/** `GET /v1/tenants/{tenantKey}/experiments/runs/{runId}/metrics/{name}` (200): one page of one metric's history. */
export const getMetricHistory = (
  tenantKey: string,
  runId: string,
  name: string,
  query: MetricHistoryQuery,
  signal?: AbortSignal,
) =>
  readRuns<MetricPointPage>(
    tenantKey,
    `${runPath(runId)}/metrics/${encodeURIComponent(name)}${encodeQuery([
      ['order', query.order],
      ['direction', query.direction],
      ['cursor', query.cursor],
      ['limit', query.limit],
    ])}`,
    'items',
    undefined,
    signal,
  );

/** `POST /v1/tenants/{tenantKey}/experiments/runs/metric-histories` (200): one outcome per series, in the order asked. */
export const postMetricHistories = (tenantKey: string, body: MetricHistoriesRequest, signal?: AbortSignal) =>
  readRuns<MetricHistoriesResponse>(tenantKey, '/metric-histories', 'series', body, signal);

/** `GET /v1/tenants/{tenantKey}/experiments/runs/{runId}/files` (200): current files, or the one at an exact path. */
export const getRunFiles = (tenantKey: string, runId: string, query: RunFilesQuery, signal?: AbortSignal) =>
  readRuns<RunFilePage>(
    tenantKey,
    `${runPath(runId)}/files${encodeQuery([
      ['path', query.path],
      ['search', query.search],
      ['content_type', query.content_type],
      ['cursor', query.cursor],
      ['limit', query.limit],
    ])}`,
    'items',
    undefined,
    signal,
  );

/** `POST /v1/tenants/{tenantKey}/experiments/runs/{runId}/tables` (200): current tables, or the one at an exact path. */
export const postRunTables = (tenantKey: string, runId: string, body: RunTablesRequest, signal?: AbortSignal) =>
  readRuns<RunTablePage>(tenantKey, `${runPath(runId)}/tables`, 'items', body, signal);

/** `POST /v1/tenants/{tenantKey}/experiments/runs/{runId}/table-preview` (200): the first rows the Run wrote. */
export const postRunTablePreview = (
  tenantKey: string,
  runId: string,
  body: RunTablePreviewRequest,
  signal?: AbortSignal,
) => readRuns<RunTablePreview>(tenantKey, `${runPath(runId)}/table-preview`, 'columns', body, signal);

/** `POST /v1/tenants/{tenantKey}/experiments/runs/{runId}/hardware` (200): one page of samples in time order. */
export const postRunHardware = (tenantKey: string, runId: string, body: RunHardwareRequest, signal?: AbortSignal) =>
  readRuns<HardwareSamplePage>(tenantKey, `${runPath(runId)}/hardware`, 'items', body, signal);

/** `POST /v1/tenants/{tenantKey}/short-links` (201). */
export async function postCreateShortLink(
  tenantKey: string,
  body: CreateShortLinkRequest,
  signal?: AbortSignal,
): Promise<CreateShortLinkResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/short-links'), 201, { body, signal }),
    201,
  );
  if (typeof raw.link_id !== 'string') malformed(201);
  return raw as unknown as CreateShortLinkResponse;
}

/** `GET /v1/tenants/{tenantKey}/short-links/{linkId}` (200). */
export async function getShortLink(
  tenantKey: string,
  linkId: string,
  signal?: AbortSignal,
): Promise<ResolvedShortLink> {
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/short-links/${encodeURIComponent(linkId)}`), 200, {
      signal,
    }),
    200,
  );
  if (typeof raw.link_id !== 'string' || typeof raw.route_kind !== 'string') malformed(200);
  return raw as unknown as ResolvedShortLink;
}

/* ── Gateway administration ────────────────────────────────────────────── */

/** `GET /v1/tenants/{tenantKey}/admin/gateway/views/{view}` (200), whose `list` is one page of what it shows. */
async function getGatewayView(
  tenantKey: string,
  view: 'overview' | 'deployments' | 'controls' | 'pricing',
  list: 'deployments' | 'models',
  query: GatewayViewQuery,
  signal?: AbortSignal,
): Promise<Record<string, unknown>> {
  const qs = encodeQuery([
    ['after', query.after],
    ['model', query.model],
    ['before', query.before],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/admin/gateway/views/${view}${qs}`), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw[list])) malformed(200);
  return raw;
}

export async function getGatewayOverviewView(tenantKey: string, query: GatewayViewQuery, signal?: AbortSignal) {
  return (await getGatewayView(tenantKey, 'overview', 'deployments', query, signal)) as unknown as GatewayOverviewView;
}

export async function getGatewayDeploymentsView(tenantKey: string, query: GatewayViewQuery, signal?: AbortSignal) {
  return (await getGatewayView(tenantKey, 'deployments', 'deployments', query, signal)) as unknown as GatewayDeploymentsView;
}

export async function getGatewayControlsView(tenantKey: string, query: GatewayViewQuery, signal?: AbortSignal) {
  return (await getGatewayView(tenantKey, 'controls', 'deployments', query, signal)) as unknown as GatewayControlsView;
}

export async function getGatewayPricingView(tenantKey: string, query: GatewayViewQuery, signal?: AbortSignal) {
  return (await getGatewayView(tenantKey, 'pricing', 'models', query, signal)) as unknown as GatewayPricingView;
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/usage/summary` (200). */
export async function postGatewayUsageSummary(
  tenantKey: string,
  body: GatewayUsageSummaryRequest,
  signal?: AbortSignal,
): Promise<GatewayUsageSummaryResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/admin/gateway/usage/summary'), 200, { body, signal }),
    200,
  );
  if (raw.section !== body.section) malformed(200);
  return raw as unknown as GatewayUsageSummaryResponse;
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/usage/models` (200). */
export async function postGatewayUsageModels(
  tenantKey: string,
  body: GatewayUsageModelsRequest,
  signal?: AbortSignal,
): Promise<GatewayUsageModelsResponse> {
  const raw = expectObject(
    await sendSameOrigin('POST', tenantApi(tenantKey, '/admin/gateway/usage/models'), 200, { body, signal }),
    200,
  );
  if (!Array.isArray(raw.models)) malformed(200);
  return raw as unknown as GatewayUsageModelsResponse;
}

/** `PATCH /v1/tenants/{tenantKey}/admin/gateway/governance-policy` (200): replaces only the sections `body` names. */
export async function patchGatewayGovernance(tenantKey: string, body: GatewayGovernancePatch): Promise<void> {
  await sendSameOrigin('PATCH', tenantApi(tenantKey, '/admin/gateway/governance-policy'), 200, { body });
}

/** `PUT /v1/tenants/{tenantKey}/admin/gateway/fallback-policy` (200). */
export async function putGatewayFallback(tenantKey: string, body: GatewayFallbackPolicy): Promise<void> {
  await sendSameOrigin('PUT', tenantApi(tenantKey, '/admin/gateway/fallback-policy'), 200, { body });
}

/** `PUT /v1/tenants/{tenantKey}/admin/gateway/capture-policy` (200). */
export async function putGatewayCapture(tenantKey: string, body: GatewayCapturePolicyWrite): Promise<void> {
  await sendSameOrigin('PUT', tenantApi(tenantKey, '/admin/gateway/capture-policy'), 200, { body });
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/model-prices` (201). */
export async function postGatewayModelPrice(tenantKey: string, body: GatewayPriceVersionWrite): Promise<void> {
  await sendSameOrigin('POST', tenantApi(tenantKey, '/admin/gateway/model-prices'), 201, { body });
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/model-prices/retire` (200). */
export async function postGatewayPriceRetirement(tenantKey: string, body: GatewayPriceRetirement): Promise<void> {
  await sendSameOrigin('POST', tenantApi(tenantKey, '/admin/gateway/model-prices/retire'), 200, { body });
}

/* ── Principals and roles to choose from ───────────────────────────────── */

/** `GET /v1/tenants/{tenantKey}/principals/choices` (200). */
export async function getPrincipalChoices(
  tenantKey: string,
  query: PrincipalChoiceQuery,
  signal?: AbortSignal,
): Promise<PrincipalChoicePage> {
  const qs = encodeQuery([
    ['after', query.after],
    ['ids', query.ids],
    ['limit', query.limit],
  ]);
  const raw = expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, `/principals/choices${qs}`), 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.choices)) malformed(200);
  return raw as unknown as PrincipalChoicePage;
}

/* ── Platform console ───────────────────────────────────────────────────── */

const PLATFORM_SESSION = '/platform/browser';

function decodePlatformSession(value: unknown): PlatformBrowserSessionView {
  const raw = expectObject(value, 200);
  if (typeof raw.principal_id !== 'string' || typeof raw.name !== 'string' || typeof raw.recent !== 'boolean') malformed(200);
  return raw as unknown as PlatformBrowserSessionView;
}

function decodeLoginInit(value: unknown): LoginInitResponse {
  const raw = expectObject(value, 200);
  if (typeof raw.authorization_url !== 'string' || typeof raw.state !== 'string') malformed(200);
  return raw as unknown as LoginInitResponse;
}

function decodeLoginSettings(value: unknown): LoginSettings {
  const raw = expectObject(value, 200);
  if (typeof raw.password_enabled !== 'boolean' || typeof raw.signup_enabled !== 'boolean' || typeof raw.signup_workspace_cap !== 'number') {
    malformed(200);
  }
  return raw as unknown as LoginSettings;
}

function decodeSocialProvider(value: unknown): SocialProviderView {
  const raw = expectObject(value, 200);
  if (typeof raw.provider !== 'string' || typeof raw.callback_url !== 'string') malformed(200);
  return raw as unknown as SocialProviderView;
}

function decodeMailSettings(value: unknown): MailSettings {
  const raw = expectObject(value, 200);
  if (raw.relay !== null && !isRecord(raw.relay)) malformed(200);
  return raw as unknown as MailSettings;
}

function decodeReservedTenant(value: unknown, status: number): ReservedTenant {
  const raw = expectObject(value, status);
  if (typeof raw.id !== 'string' || typeof raw.invitation_link !== 'string' || !isRecord(raw.invitation)) malformed(status);
  return raw as unknown as ReservedTenant;
}

/** The set members of `query` as a query string, or nothing. */
function directoryQuery(query: TenantListQuery | PlatformPrincipalQuery): string {
  const params = new URLSearchParams();
  for (const [name, value] of Object.entries(query)) {
    if (value !== undefined && value !== null && value !== '') params.set(name, String(value));
  }
  return params.size ? `?${params}` : '';
}

/** `GET /platform/browser/methods` (200). */
export async function getPlatformMethods(signal?: AbortSignal): Promise<PlatformSignInMethods> {
  const raw = expectObject(await sendSameOrigin('GET', `${PLATFORM_SESSION}/methods`, 200, { signal }), 200);
  if (typeof raw.password !== 'boolean' || typeof raw.oidc !== 'boolean') malformed(200);
  return raw as unknown as PlatformSignInMethods;
}

/** `GET /platform/browser/session` (200). */
export async function getPlatformSession(signal?: AbortSignal): Promise<PlatformBrowserSessionView> {
  return decodePlatformSession(await sendSameOrigin('GET', `${PLATFORM_SESSION}/session`, 200, { signal }));
}

/** `POST /platform/browser/password/login` (200). */
export async function postPlatformPasswordLogin(body: PlatformPasswordLoginRequest): Promise<PlatformBrowserSessionView> {
  return decodePlatformSession(await sendSameOrigin('POST', `${PLATFORM_SESSION}/password/login`, 200, { body }));
}

/** `POST /platform/browser/password/reauth` (200). */
export async function postPlatformPasswordReauth(body: PlatformPasswordReauthRequest): Promise<PlatformBrowserSessionView> {
  return decodePlatformSession(await sendSameOrigin('POST', `${PLATFORM_SESSION}/password/reauth`, 200, { body }));
}

/** `POST /platform/browser/oidc/login` (200). */
export async function postPlatformOidcLogin(): Promise<LoginInitResponse> {
  return decodeLoginInit(await sendSameOrigin('POST', `${PLATFORM_SESSION}/oidc/login`, 200));
}

/** `POST /platform/browser/oidc/reauth` (200). */
export async function postPlatformOidcReauth(): Promise<LoginInitResponse> {
  return decodeLoginInit(await sendSameOrigin('POST', `${PLATFORM_SESSION}/oidc/reauth`, 200));
}

/** `DELETE /platform/browser/oidc/reauth` (204). */
export async function deletePlatformOidcReauth(): Promise<void> {
  await sendSameOrigin('DELETE', `${PLATFORM_SESSION}/oidc/reauth`, 204, { expectEmpty: true });
}

/** `POST /platform/browser/oidc/callback` (200). */
export async function postPlatformOidcCallback(body: PlatformCallbackRequest): Promise<PlatformBrowserSessionView> {
  return decodePlatformSession(await sendSameOrigin('POST', `${PLATFORM_SESSION}/oidc/callback`, 200, { body }));
}

/** `POST /platform/browser/logout` (204). */
export async function postPlatformLogout(): Promise<void> {
  await sendSameOrigin('POST', `${PLATFORM_SESSION}/logout`, 204, { expectEmpty: true });
}

/** `GET /platform/overview` (200). */
export async function getPlatformOverview(signal?: AbortSignal): Promise<PlatformOverview> {
  const raw = expectObject(await sendSameOrigin('GET', '/platform/overview', 200, { signal }), 200);
  if (typeof raw.active_workspaces !== 'number' || typeof raw.mail_relay_configured !== 'boolean') malformed(200);
  decodeLoginSettings(raw.login_settings);
  return raw as unknown as PlatformOverview;
}

const PLATFORM_TELEMETRY = '/platform/telemetry';

/** `GET /platform/telemetry/status` (200). */
export async function getTelemetryStatus(signal?: AbortSignal): Promise<TelemetryStatus> {
  const raw = expectObject(await sendSameOrigin('GET', `${PLATFORM_TELEMETRY}/status`, 200, { signal }), 200);
  if (typeof raw.metrics !== 'string' || !isRecord(raw.traces) || typeof raw.traces.state !== 'string') malformed(200);
  return raw as unknown as TelemetryStatus;
}

/** `POST /platform/telemetry/metrics/query` (200): one answer per requested panel, in request order. */
export async function postMetricsQuery(body: MetricsQueryRequest, signal?: AbortSignal): Promise<MetricsQueryResponse> {
  const raw = expectObject(await sendSameOrigin('POST', `${PLATFORM_TELEMETRY}/metrics/query`, 200, { body, signal }), 200);
  if (
    typeof raw.from !== 'string' ||
    typeof raw.to !== 'string' ||
    typeof raw.step_seconds !== 'number' ||
    !Array.isArray(raw.panels) ||
    !raw.panels.every((panel) => isRecord(panel) && isRecord(panel.outcome))
  ) {
    malformed(200);
  }
  return raw as unknown as MetricsQueryResponse;
}

/** `POST /platform/telemetry/traces/search` (200). */
export async function postServerTraceSearch(body: TraceSearchRequest, signal?: AbortSignal): Promise<TraceSearchResponse> {
  const raw = expectObject(await sendSameOrigin('POST', `${PLATFORM_TELEMETRY}/traces/search`, 200, { body, signal }), 200);
  if (typeof raw.from !== 'string' || typeof raw.to !== 'string' || !Array.isArray(raw.traces)) malformed(200);
  return raw as unknown as TraceSearchResponse;
}

/** `GET /platform/telemetry/traces/{traceId}` (200): one page of its server spans. */
export async function getServerTrace(traceId: string, cursor?: string, signal?: AbortSignal): Promise<ServerTraceDetail> {
  const page = cursor ? `?cursor=${encodeURIComponent(cursor)}` : '';
  const raw = expectObject(
    await sendSameOrigin('GET', `${PLATFORM_TELEMETRY}/traces/${encodeURIComponent(traceId)}${page}`, 200, { signal }),
    200,
  );
  if (!Array.isArray(raw.spans) || !isRecord(raw.coverage)) malformed(200);
  return raw as unknown as ServerTraceDetail;
}

/** `PUT /platform/login-settings` (200). */
export async function putLoginSettings(body: LoginSettingsInput): Promise<LoginSettings> {
  return decodeLoginSettings(await sendSameOrigin('PUT', '/platform/login-settings', 200, { body }));
}

/** `GET /platform/tenants` (200). */
export async function getPlatformTenants(query: TenantListQuery, signal?: AbortSignal): Promise<TenantListResponse> {
  const raw = expectObject(await sendSameOrigin('GET', `/platform/tenants${directoryQuery(query)}`, 200, { signal }), 200);
  if (!Array.isArray(raw.tenants) || !raw.tenants.every((row) => isRecord(row) && typeof row.id === 'string')) malformed(200);
  return raw as unknown as TenantListResponse;
}

/** `PUT /platform/tenants/{id}/status` (200). */
export async function putTenantStatus(tenantId: string, body: SetTenantStatusRequest): Promise<void> {
  await sendSameOrigin('PUT', `/platform/tenants/${encodeURIComponent(tenantId)}/status`, 200, { body, expectEmpty: true });
}

const tenantPolicyPath = (tenantId: string) => `/platform/tenants/${encodeURIComponent(tenantId)}/policy`;

/** `GET /platform/tenants/{id}/policy` (200). */
export async function getTenantResources(tenantId: string, signal?: AbortSignal): Promise<OperatorResourcesView> {
  const raw = expectObject(await sendSameOrigin('GET', tenantPolicyPath(tenantId), 200, { signal, exactIntegers: true }), 200);
  if (typeof raw.revision !== 'string' || !isRecord(raw.resources) || !Array.isArray(raw.budgets) || !isRecord(raw.usage)) malformed(200);
  return raw as unknown as OperatorResourcesView;
}

/** `PUT /platform/tenants/{id}/policy` (200): refused when the policy moved past `expected_revision`. */
export async function putTenantResources(tenantId: string, body: PutTenantResourcesRequest): Promise<void> {
  await sendSameOrigin('PUT', tenantPolicyPath(tenantId), 200, { body });
}

/** `POST /platform/tenants/reservations` (201). */
export async function postTenantReservation(body: ReserveTenantRequest): Promise<ReservedTenant> {
  return decodeReservedTenant(await sendSameOrigin('POST', '/platform/tenants/reservations', 201, { body }), 201);
}

/** `POST /platform/tenants/{id}/owner-invitation` (200). */
export async function postOwnerInvitation(tenantId: string, body: ReplaceOwnerInvitationRequest): Promise<ReservedTenant> {
  return decodeReservedTenant(
    await sendSameOrigin('POST', `/platform/tenants/${encodeURIComponent(tenantId)}/owner-invitation`, 200, { body }),
    200,
  );
}

/** `DELETE /platform/tenants/{id}/owner-invitation` (204). */
export async function deleteOwnerInvitation(tenantId: string): Promise<void> {
  await sendSameOrigin('DELETE', `/platform/tenants/${encodeURIComponent(tenantId)}/owner-invitation`, 204, { expectEmpty: true });
}

/** `GET /platform/admins` (200). */
export async function getPlatformAdmins(query: PlatformPrincipalQuery, signal?: AbortSignal): Promise<PlatformPrincipalListResponse> {
  const raw = expectObject(await sendSameOrigin('GET', `/platform/admins${directoryQuery(query)}`, 200, { signal }), 200);
  if (!Array.isArray(raw.principals) || !raw.principals.every((row) => isRecord(row) && typeof row.principal_id === 'string')) {
    malformed(200);
  }
  return raw as unknown as PlatformPrincipalListResponse;
}

/** `POST /platform/admins` (200). */
export async function postPlatformAdmin(body: RegisterPlatformAdminRequest): Promise<RegisterPlatformAdminResponse> {
  const raw = expectObject(await sendSameOrigin('POST', '/platform/admins', 200, { body }), 200);
  if (typeof raw.principal_id !== 'string') malformed(200);
  return raw as unknown as RegisterPlatformAdminResponse;
}

/** `PUT /platform/admins/{id}/status` (204). */
export async function putPlatformAdminStatus(principalId: string, body: SetPlatformPrincipalStatusRequest): Promise<void> {
  await sendSameOrigin('PUT', `/platform/admins/${encodeURIComponent(principalId)}/status`, 204, { body, expectEmpty: true });
}

/** `PUT /platform/admins/{id}/password` (204). */
export async function putPlatformAdminPassword(principalId: string, body: SetPlatformPasswordRequest): Promise<void> {
  await sendSameOrigin('PUT', `/platform/admins/${encodeURIComponent(principalId)}/password`, 204, { body, expectEmpty: true });
}

/** `GET /platform/social/providers` (200). */
export async function getSocialProviders(signal?: AbortSignal): Promise<SocialProvidersResponse> {
  const raw = expectObject(await sendSameOrigin('GET', '/platform/social/providers', 200, { signal }), 200);
  if (!Array.isArray(raw.providers)) malformed(200);
  raw.providers.forEach(decodeSocialProvider);
  return raw as unknown as SocialProvidersResponse;
}

/** `PUT /platform/social/providers/{provider}` (200). */
export async function putSocialProvider(provider: SocialProvider, body: ConfigureSocialProviderRequest): Promise<SocialProviderView> {
  return decodeSocialProvider(await sendSameOrigin('PUT', `/platform/social/providers/${provider}`, 200, { body }));
}

/** `POST /platform/social/providers/{provider}/test` (200). */
export async function postSocialProviderTest(provider: SocialProvider, body: SocialProviderTestRequest): Promise<SocialProviderTestResponse> {
  const raw = expectObject(await sendSameOrigin('POST', `/platform/social/providers/${provider}/test`, 200, { body }), 200);
  if (typeof raw.authorization_url !== 'string') malformed(200);
  return raw as unknown as SocialProviderTestResponse;
}

/** `PUT /platform/social/providers/{provider}/enabled` (200). */
export async function putSocialProviderEnabled(provider: SocialProvider, body: EnableSocialProviderRequest): Promise<SocialProviderView> {
  return decodeSocialProvider(await sendSameOrigin('PUT', `/platform/social/providers/${provider}/enabled`, 200, { body }));
}

/** `GET /platform/mail` (200). */
export async function getMailSettings(signal?: AbortSignal): Promise<MailSettings> {
  return decodeMailSettings(await sendSameOrigin('GET', '/platform/mail', 200, { signal }));
}

/** `PUT /platform/mail` (200). */
export async function putMailSettings(body: ConfigureMailRelayRequest): Promise<MailSettings> {
  return decodeMailSettings(await sendSameOrigin('PUT', '/platform/mail', 200, { body }));
}

/** `POST /platform/mail/test` (200). */
export async function postMailTest(body: MailTestRequest): Promise<MailTestResponse> {
  const raw = expectObject(await sendSameOrigin('POST', '/platform/mail/test', 200, { body }), 200);
  if (typeof raw.accepted !== 'boolean') malformed(200);
  return raw as unknown as MailTestResponse;
}

/* ── Workspace security settings ───────────────────────────────────────── */

function decodeHumanConnection(value: unknown, status: number): HumanConnectionView {
  const raw = expectObject(value, status);
  if (typeof raw.id !== 'string' || typeof raw.revision !== 'number' || typeof raw.issuer !== 'string') malformed(status);
  return raw as unknown as HumanConnectionView;
}

function decodeLoginPolicy(value: unknown, status: number): LoginPolicyView {
  const raw = expectObject(value, status);
  if (
    typeof raw.require_company_sso !== 'boolean' ||
    typeof raw.revision !== 'number' ||
    typeof raw.users_without_company_identity !== 'number'
  ) {
    malformed(status);
  }
  return raw as unknown as LoginPolicyView;
}

/** `GET /v1/tenants/{tenantKey}/identity/oidc/connections` (200). */
export async function getHumanConnections(tenantKey: string, signal?: AbortSignal): Promise<HumanConnectionsResponse> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/identity/oidc/connections'), 200, { signal }), 200);
  for (const held of [raw.active, raw.candidate]) if (held) decodeHumanConnection(held, 200);
  return raw as unknown as HumanConnectionsResponse;
}

/** `PUT /v1/tenants/{tenantKey}/identity/oidc/candidate` (200). */
export async function putConnectionCandidate(tenantKey: string, body: ConnectionInput): Promise<HumanConnectionView> {
  return decodeHumanConnection(await sendSameOrigin('PUT', tenantApi(tenantKey, '/identity/oidc/candidate'), 200, { body }), 200);
}

/** `POST /v1/tenants/{tenantKey}/identity/oidc/candidate/test` (200). */
export async function postConnectionTest(tenantKey: string, body: ConnectionTestRequest): Promise<ConnectionTestResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/identity/oidc/candidate/test'), 200, { body }), 200);
  if (typeof raw.authorization_url !== 'string') malformed(200);
  return raw as unknown as ConnectionTestResponse;
}

/** `POST /v1/tenants/{tenantKey}/identity/oidc/candidate/activate` (200). */
export async function postConnectionActivate(tenantKey: string, body: ConnectionActivate): Promise<HumanConnectionView> {
  return decodeHumanConnection(await sendSameOrigin('POST', tenantApi(tenantKey, '/identity/oidc/candidate/activate'), 200, { body }), 200);
}

/** `POST /v1/tenants/{tenantKey}/identity/oidc/active/deactivate` (204). */
export async function postDeactivateConnection(tenantKey: string): Promise<void> {
  await sendSameOrigin('POST', tenantApi(tenantKey, '/identity/oidc/active/deactivate'), 204, { expectEmpty: true });
}

/** `DELETE /v1/tenants/{tenantKey}/identity/oidc/connections/{id}` (204). */
export async function deleteHumanConnection(tenantKey: string, id: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/identity/oidc/connections/${encodeURIComponent(id)}`), 204, { expectEmpty: true });
}

/** `POST /v1/tenants/{tenantKey}/identity/oidc/connections/{id}/renew-encryption` (200). */
export async function postRenewHumanConnection(tenantKey: string, id: string): Promise<HumanConnectionView> {
  const path = tenantApi(tenantKey, `/identity/oidc/connections/${encodeURIComponent(id)}/renew-encryption`);
  return decodeHumanConnection(await sendSameOrigin('POST', path, 200), 200);
}

/** `GET /v1/tenants/{tenantKey}/identity/login-policy` (200). */
export async function getLoginPolicy(tenantKey: string, signal?: AbortSignal): Promise<LoginPolicyView> {
  return decodeLoginPolicy(await sendSameOrigin('GET', tenantApi(tenantKey, '/identity/login-policy'), 200, { signal }), 200);
}

/** `PUT /v1/tenants/{tenantKey}/identity/login-policy` (200). */
export async function putLoginPolicy(tenantKey: string, body: LoginPolicyChange): Promise<LoginPolicyView> {
  return decodeLoginPolicy(await sendSameOrigin('PUT', tenantApi(tenantKey, '/identity/login-policy'), 200, { body }), 200);
}

function providerCredentialPath(tenantKey: string, name: string, action = ''): string {
  return tenantApi(tenantKey, `/admin/gateway/provider-credentials/${encodeURIComponent(name)}${action}`);
}

function decodeProviderCredential(value: unknown, status: number): ProviderCredentialView {
  const raw = expectObject(value, status);
  if (typeof raw.name !== 'string' || typeof raw.state !== 'string') malformed(status);
  return raw as unknown as ProviderCredentialView;
}

/** `GET /v1/tenants/{tenantKey}/admin/gateway/views/credentials` (200): redacted keys with the deployments naming each. */
export async function listProviderCredentials(
  tenantKey: string,
  query: GatewayViewQuery,
  signal?: AbortSignal,
): Promise<ProviderCredentialInventory> {
  const qs = encodeQuery([
    ['after', query.after],
    ['limit', query.limit],
    ['name', query.name],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/admin/gateway/views/credentials${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.credentials)) malformed(200);
  return raw as unknown as ProviderCredentialInventory;
}

/** `PUT /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}` (200): create or replace. */
export async function putProviderCredential(tenantKey: string, body: ProviderCredentialWrite): Promise<ProviderCredentialView> {
  return decodeProviderCredential(await sendSameOrigin('PUT', providerCredentialPath(tenantKey, body.name), 200, { body }), 200);
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/revoke` (200). */
export async function postRevokeProviderCredential(tenantKey: string, name: string): Promise<ProviderCredentialView> {
  return decodeProviderCredential(await sendSameOrigin('POST', providerCredentialPath(tenantKey, name, '/revoke'), 200), 200);
}

/** `POST /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/renew-encryption` (200). */
export async function postRenewProviderCredential(tenantKey: string, name: string): Promise<ProviderCredentialView> {
  return decodeProviderCredential(await sendSameOrigin('POST', providerCredentialPath(tenantKey, name, '/renew-encryption'), 200), 200);
}

function decodeOperatorConnection(value: unknown, status: number): OperatorConnectionView {
  const raw = expectObject(value, status);
  if (typeof raw.connection_id !== 'string' || typeof raw.provider !== 'string') malformed(status);
  return raw as unknown as OperatorConnectionView;
}

/** `GET /v1/tenants/{tenantKey}/operator-connections` (200). */
export async function listOperatorConnections(
  tenantKey: string,
  query: OperatorConnectionQuery,
  signal?: AbortSignal,
): Promise<OperatorConnectionPage> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['after', query.after],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/operator-connections${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.connections)) malformed(200);
  return raw as unknown as OperatorConnectionPage;
}

/** `PATCH /v1/tenants/{tenantKey}/operator-connections/{connectionId}` (200): omitted fields are preserved. */
export async function patchOperatorConnection(
  tenantKey: string,
  id: OperatorConnectionId,
  body: UpdateOperatorConnectionRequest,
): Promise<OperatorConnectionView> {
  const path = tenantApi(tenantKey, `/operator-connections/${encodeURIComponent(id)}`);
  return decodeOperatorConnection(await sendSameOrigin('PATCH', path, 200, { body }), 200);
}

function destinationPath(tenantKey: string, id: DestinationId): string {
  return tenantApi(tenantKey, `/destinations/${encodeURIComponent(id)}`);
}

function decodeDestination(value: unknown, status: number): DestinationView {
  const raw = expectObject(value, status);
  if (typeof raw.destination_id !== 'string' || !isRecord(raw.channel)) malformed(status);
  return raw as unknown as DestinationView;
}

/** `GET /v1/tenants/{tenantKey}/destinations` (200): one page in name order. */
export async function listDestinations(tenantKey: string, query: DestinationQuery, signal?: AbortSignal): Promise<DestinationPage> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['after', query.after],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/destinations${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.destinations)) malformed(200);
  return raw as unknown as DestinationPage;
}

/** `GET /v1/tenants/{tenantKey}/destinations/{destinationId}` (200). */
export async function getDestination(tenantKey: string, id: DestinationId, signal?: AbortSignal): Promise<DestinationView> {
  return decodeDestination(await sendSameOrigin('GET', destinationPath(tenantKey, id), 200, { signal }), 200);
}

/** `POST /v1/tenants/{tenantKey}/destinations` (201). */
export async function postDestination(tenantKey: string, body: CreateDestinationRequest): Promise<DestinationView> {
  return decodeDestination(await sendSameOrigin('POST', tenantApi(tenantKey, '/destinations'), 201, { body }), 201);
}

/** `PATCH /v1/tenants/{tenantKey}/destinations/{destinationId}` (200): omitted fields are preserved. */
export async function patchDestination(tenantKey: string, id: DestinationId, body: UpdateDestinationRequest): Promise<DestinationView> {
  return decodeDestination(await sendSameOrigin('PATCH', destinationPath(tenantKey, id), 200, { body }), 200);
}

/** `DELETE /v1/tenants/{tenantKey}/destinations/{destinationId}` (204). */
export async function deleteDestination(tenantKey: string, id: DestinationId): Promise<void> {
  await sendSameOrigin('DELETE', destinationPath(tenantKey, id), 204, { expectEmpty: true });
}

/** `POST /v1/tenants/{tenantKey}/destination-tests` (200): sends one real, marked message and saves nothing. */
export async function postDestinationTest(tenantKey: string, body: DestinationTestRequest): Promise<DestinationTestResult> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/destination-tests'), 200, { body }), 200);
  if (typeof raw.outcome !== 'string') malformed(200);
  return raw as unknown as DestinationTestResult;
}

/** `POST /v1/tenants/{tenantKey}/destination-references/search` (200): one page of the Card versions that send to a destination. */
export async function postDestinationReferenceSearch(
  tenantKey: string,
  body: SearchDestinationReferencesRequest,
  signal?: AbortSignal,
): Promise<SearchDestinationReferencesResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/destination-references/search'), 200, { body, signal }), 200);
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as SearchDestinationReferencesResponse;
}

/** `POST /v1/tenants/{tenantKey}/destination-tests/search` (200): one page of recorded test sends, newest first. */
export async function postDestinationTestSearch(
  tenantKey: string,
  body: SearchDestinationTestsRequest,
  signal?: AbortSignal,
): Promise<SearchDestinationTestsResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/destination-tests/search'), 200, { body, signal }), 200);
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as SearchDestinationTestsResponse;
}

/** `POST /v1/tenants/{tenantKey}/destination-deliveries/latest` (200): the newest outcome of each named destination that has one. */
export async function postLatestDeliveries(
  tenantKey: string,
  body: LatestDeliveriesRequest,
  signal?: AbortSignal,
): Promise<LatestDeliveriesResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/destination-deliveries/latest'), 200, { body, signal }), 200);
  if (!Array.isArray(raw.deliveries)) malformed(200);
  return raw as unknown as LatestDeliveriesResponse;
}

/** `POST /v1/tenants/{tenantKey}/destination-deliveries/search` (200): one page of dispatches at their latest outcome, newest first. */
export async function postDeliverySearch(
  tenantKey: string,
  body: SearchDeliveriesRequest,
  signal?: AbortSignal,
): Promise<SearchDeliveriesResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/destination-deliveries/search'), 200, { body, signal }), 200);
  if (!Array.isArray(raw.items)) malformed(200);
  return raw as unknown as SearchDeliveriesResponse;
}

/** `GET /v1/tenants/{tenantKey}/destination-deliveries/{dispatchId}` (200): one dispatch and its execution's other reactions. */
export async function getDelivery(tenantKey: string, id: OperatorDispatchId, signal?: AbortSignal): Promise<DestinationDeliveryDetail> {
  const path = tenantApi(tenantKey, `/destination-deliveries/${encodeURIComponent(id)}`);
  const raw = expectObject(await sendSameOrigin('GET', path, 200, { signal }), 200);
  if (!Array.isArray(raw.attempts) || !raw.attempts.length || !Array.isArray(raw.siblings)) malformed(200);
  return raw as unknown as DestinationDeliveryDetail;
}

/** `POST /v1/tenants/{tenantKey}/operator-connections/{connectionId}/renew-encryption` (200). */
export async function postRenewOperatorConnection(tenantKey: string, id: OperatorConnectionId): Promise<OperatorConnectionView> {
  const path = tenantApi(tenantKey, `/operator-connections/${encodeURIComponent(id)}/renew-encryption`);
  return decodeOperatorConnection(await sendSameOrigin('POST', path, 200), 200);
}

function decodeTrustedIssuer(value: unknown, status: number): TrustedIssuerView {
  const raw = expectObject(value, status);
  if (typeof raw.issuer !== 'string') malformed(status);
  return raw as unknown as TrustedIssuerView;
}

/** `GET /v1/tenants/{tenantKey}/admin/trusted-issuers` (200). */
export async function listTrustedIssuers(
  tenantKey: string,
  query: TrustedIssuerQuery,
  signal?: AbortSignal,
): Promise<TrustedIssuerPage> {
  const qs = encodeQuery([
    ['secret_only', query.secret_only],
    ['limit', query.limit],
    ['after', query.after],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/admin/trusted-issuers${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.issuers)) malformed(200);
  return raw as unknown as TrustedIssuerPage;
}

/** `PUT /v1/tenants/{tenantKey}/admin/trusted-issuers/client-secret?issuer=` (200). */
export async function putTrustedIssuerSecret(
  tenantKey: string,
  issuer: string,
  body: ReplaceTrustedIssuerSecretRequest,
): Promise<TrustedIssuerView> {
  const path = tenantApi(tenantKey, `/admin/trusted-issuers/client-secret${encodeQuery([['issuer', issuer]])}`);
  return decodeTrustedIssuer(await sendSameOrigin('PUT', path, 200, { body }), 200);
}

/** `POST /v1/tenants/{tenantKey}/admin/trusted-issuers/renew-encryption?issuer=` (200). */
export async function postRenewTrustedIssuer(tenantKey: string, issuer: string): Promise<TrustedIssuerView> {
  const path = tenantApi(tenantKey, `/admin/trusted-issuers/renew-encryption${encodeQuery([['issuer', issuer]])}`);
  return decodeTrustedIssuer(await sendSameOrigin('POST', path, 200), 200);
}

function tableExpirationPath(tenantKey: string, namespace: string, name: string): string {
  return tenantApi(tenantKey, `/bifrost/tables/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}/expiration`);
}

function decodeTableExpiration(value: unknown, status: number): TableExpirationView {
  const raw = expectObject(value, status);
  if (typeof raw.namespace !== 'string' || typeof raw.name !== 'string' || typeof raw.owner !== 'string') malformed(status);
  return raw as unknown as TableExpirationView;
}

/** `GET /v1/tenants/{tenantKey}/bifrost/expiration` (200): one bounded page of expirable tables. */
export async function listTableExpirations(
  tenantKey: string,
  query: TableExpirationListQuery,
  signal?: AbortSignal,
): Promise<TableExpirationList> {
  const qs = encodeQuery([
    ['limit', query.limit],
    ['cursor', query.cursor],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/bifrost/expiration${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.tables)) malformed(200);
  return raw as unknown as TableExpirationList;
}

/** `PUT /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration` (200): a null horizon keeps data indefinitely. */
export async function putTableExpiration(
  tenantKey: string,
  namespace: string,
  name: string,
  body: PutTableExpirationRequest,
): Promise<TableExpirationView> {
  return decodeTableExpiration(await sendSameOrigin('PUT', tableExpirationPath(tenantKey, namespace, name), 200, { body }), 200);
}

/** `DELETE /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration` (200): the table inherits again. */
export async function deleteTableExpiration(tenantKey: string, namespace: string, name: string): Promise<TableExpirationView> {
  return decodeTableExpiration(await sendSameOrigin('DELETE', tableExpirationPath(tenantKey, namespace, name), 200), 200);
}

/** `GET /v1/tenants/{tenantKey}/bifrost/expiration/default` (200). */
export async function getDefaultRetention(tenantKey: string, signal?: AbortSignal): Promise<TenantDefaultRetention> {
  return expectObject(
    await sendSameOrigin('GET', tenantApi(tenantKey, '/bifrost/expiration/default'), 200, { signal }),
    200,
  ) as unknown as TenantDefaultRetention;
}

/** `PUT /v1/tenants/{tenantKey}/bifrost/expiration/default` (200). */
export async function putDefaultRetention(tenantKey: string, body: TenantDefaultRetention): Promise<TenantDefaultRetention> {
  return expectObject(
    await sendSameOrigin('PUT', tenantApi(tenantKey, '/bifrost/expiration/default'), 200, { body }),
    200,
  ) as unknown as TenantDefaultRetention;
}

/* ── Access ────────────────────────────────────────────────────────────── */

/** `GET /v1/access/permissions?tenant=` (200): the shared permission vocabulary, which grants nothing. */
export async function getPermissionCatalog(tenantKey: string, signal?: AbortSignal): Promise<PermissionCatalog> {
  const raw = expectObject(await sendSameOrigin('GET', `/v1/access/permissions${encodeQuery([['tenant', tenantKey]])}`, 200, { signal }), 200);
  if (!Array.isArray(raw.permissions)) malformed(200);
  return raw as unknown as PermissionCatalog;
}

/** `GET /v1/tenants/{tenantKey}/access/counts` (200). */
export async function getAccessCounts(tenantKey: string, signal?: AbortSignal): Promise<AccessCounts> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/access/counts'), 200, { signal }), 200);
  if (typeof raw.roles !== 'number' || !isRecord(raw.people) || !isRecord(raw.services)) malformed(200);
  return raw as unknown as AccessCounts;
}

/** `GET /v1/tenants/{tenantKey}/principals` (200): one page of accounts, with counts over the whole filter. */
export async function listPrincipals(tenantKey: string, query: PrincipalQuery, signal?: AbortSignal): Promise<PrincipalPage> {
  const qs = encodeQuery([
    ['kind', query.kind],
    ['limit', query.limit],
    ['name', query.name],
    ['email', query.email],
    ['role', query.role],
    ['after', query.after],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/principals${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.principals) || !isRecord(raw.counts)) malformed(200);
  return raw as unknown as PrincipalPage;
}

/** `GET /v1/tenants/{tenantKey}/principals/{principalId}/access` (200): one page of grants and what they add up to. */
export async function getPrincipalAccess(tenantKey: string, principalId: string, after: string | null, signal?: AbortSignal): Promise<AccessSummary> {
  const path = `/principals/${encodeURIComponent(principalId)}/access${encodeQuery([['after', after]])}`;
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, path), 200, { signal }), 200);
  if (!Array.isArray(raw.grants) || typeof raw.status !== 'string') malformed(200);
  return raw as unknown as AccessSummary;
}

/** `POST /v1/tenants/{tenantKey}/principals` (200): the account, its optional grant and its first key, all or nothing. */
export async function postServiceAccount(tenantKey: string, body: CreateServicePrincipalRequest): Promise<CreateServicePrincipalResponse> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/principals'), 200, { body }), 200);
  if (typeof raw.principal_id !== 'string' || typeof raw.credential !== 'string') malformed(200);
  return raw as unknown as CreateServicePrincipalResponse;
}

/** `POST /v1/tenants/{tenantKey}/principals/{principalId}/credentials` (200): another key for a Service account, which takes no body. */
export async function postServiceCredential(tenantKey: string, principalId: string): Promise<IssuedCredential> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, principalCredentialsBasePath(principalId)), 200), 200);
  if (typeof raw.id !== 'string' || typeof raw.credential !== 'string') malformed(200);
  return raw as unknown as IssuedCredential;
}

/** `POST /v1/tenants/{tenantKey}/principals/{principalId}/revoke` (200, empty): suspends the account. */
export async function postSuspendPrincipal(tenantKey: string, principalId: string, body: RevokePrincipalRequest): Promise<void> {
  await sendSameOrigin('POST', tenantApi(tenantKey, `/principals/${encodeURIComponent(principalId)}/revoke`), 200, { body, expectEmpty: true });
}

/** `POST /v1/tenants/{tenantKey}/access/bindings` (200). */
export async function postRoleBinding(tenantKey: string, body: CreateRoleBindingRequest): Promise<void> {
  await sendSameOrigin('POST', tenantApi(tenantKey, '/access/bindings'), 200, { body, expectEmpty: true });
}

/** `DELETE /v1/tenants/{tenantKey}/access/bindings/{bindingId}` (200). */
export async function deleteRoleBinding(tenantKey: string, bindingId: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/access/bindings/${encodeURIComponent(bindingId)}`), 200, { expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/access/roles` (200): 50 roles by name, or the one named exactly. */
export async function listRoles(tenantKey: string, query: RoleQuery, signal?: AbortSignal): Promise<RoleList> {
  const qs = encodeQuery([
    ['q', query.q],
    ['name', query.name],
    ['after', query.after],
  ]);
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, `/access/roles${qs}`), 200, { signal }), 200);
  if (!Array.isArray(raw.roles)) malformed(200);
  return raw as unknown as RoleList;
}

/** `PUT /v1/tenants/{tenantKey}/access/roles/{role}` (200): replaces a custom role whole, or with `createOnly` creates it and answers 409 when the name is taken. */
export async function putRole(tenantKey: string, role: string, body: PutRoleRequest, createOnly: boolean): Promise<RoleView> {
  const raw = expectObject(await sendSameOrigin('PUT', tenantApi(tenantKey, `/access/roles/${encodeURIComponent(role)}`), 200, { body, createOnly }), 200);
  if (typeof raw.name !== 'string') malformed(200);
  return raw as unknown as RoleView;
}

/** `DELETE /v1/tenants/{tenantKey}/access/roles/{role}` (200): refused while anyone holds it. */
export async function deleteRole(tenantKey: string, role: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/access/roles/${encodeURIComponent(role)}`), 200, { expectEmpty: true });
}

/** `GET /v1/tenants/{tenantKey}/principals/users/invitations` (200): pending invitations, never their links. */
export async function listInvitations(tenantKey: string, signal?: AbortSignal): Promise<UserInvitationList> {
  const raw = expectObject(await sendSameOrigin('GET', tenantApi(tenantKey, '/principals/users/invitations'), 200, { signal }), 200);
  if (!Array.isArray(raw.invitations)) malformed(200);
  return raw as unknown as UserInvitationList;
}

/** `POST /v1/tenants/{tenantKey}/principals/users/invitations` (201): each link is returned once. */
export async function postInvitations(tenantKey: string, body: CreateUserInvitationRequest): Promise<IssuedUserInvitations> {
  const raw = expectObject(await sendSameOrigin('POST', tenantApi(tenantKey, '/principals/users/invitations'), 201, { body }), 201);
  if (!Array.isArray(raw.invitations)) malformed(201);
  return raw as unknown as IssuedUserInvitations;
}

/** `POST /v1/tenants/{tenantKey}/principals/users/invitations/{id}/resend` (200): replaces the link, returned once. */
export async function postResendInvitation(tenantKey: string, id: string): Promise<IssuedUserInvitation> {
  const path = tenantApi(tenantKey, `/principals/users/invitations/${encodeURIComponent(id)}/resend`);
  const raw = expectObject(await sendSameOrigin('POST', path, 200), 200);
  if (typeof raw.invitation_link !== 'string' || !isRecord(raw.invitation)) malformed(200);
  return raw as unknown as IssuedUserInvitation;
}

/** `DELETE /v1/tenants/{tenantKey}/principals/users/invitations/{id}` (204). */
export async function deleteInvitation(tenantKey: string, id: string): Promise<void> {
  await sendSameOrigin('DELETE', tenantApi(tenantKey, `/principals/users/invitations/${encodeURIComponent(id)}`), 204, { expectEmpty: true });
}
