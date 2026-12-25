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
  AnalyticsAsset,
  AnalyticsAssetList,
  AnalyticsExecution,
  AnalyticsHome,
  ApprovalReceipt,
  BifrostTableDescription,
  BifrostTableEntry,
  BrowserLoginRequest,
  BrowserLoginResponse,
  BrowserLogoutRequest,
  BrowserSessionQuery,
  BrowserSessionView,
  BrowserSessionsResponse,
  CancelExecutionResponse,
  CardInventoryResponse,
  CodeReviewReport,
  Confidence,
  ConnectionActivate,
  ConnectionInput,
  ConnectionTestRequest,
  ConnectionTestResponse,
  ContactRequest,
  ContactVerifyRequest,
  Coverage,
  CreateAnalyticsAssetRequest,
  CreateShortLinkRequest,
  CreateShortLinkResponse,
  CreateUserCredentialRequest,
  CredentialListQuery,
  CredentialListResponse,
  CurrentUserProfile,
  DashboardExecution,
  DecideApprovalRequest,
  DiscoveryPage,
  DiscoveryQuery,
  DiscoveryRequest,
  DiscoveryVerifyRequest,
  DownloadInitResponse,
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
  Finding,
  FindingFeedbackPage,
  FindingFeedbackQuery,
  GatewayViewQuery,
  GetCardResponse,
  HomeServicesRequest,
  HomeServicesResponse,
  HumanConnectionsResponse,
  HumanConnectionView,
  InvocationPage,
  IssuedCredential,
  JsonValue,
  LoginMethodsQuery,
  ListAnalyticsAssetsQuery,
  LoginMethodsResponse,
  LoginPolicyChange,
  LoginPolicyView,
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
  PasswordChangeRequest,
  PasswordLoginRequest,
  PasswordResetCodeRequest,
  PasswordResetRequest,
  PasswordSignupRequest,
  ProofStatusResponse,
  ProviderCredentialInventory,
  ProviderCredentialView,
  ProviderCredentialWrite,
  Publication,
  PublicationPage,
  PublicationSelector,
  PutTableExpirationRequest,
  Remediation,
  ReplaceTrustedIssuerSecretRequest,
  ResolvedShortLink,
  RumExplorer,
  RumExplorerQuery,
  SelectAnalyticsHomeRequest,
  Severity,
  SignupBeginRequestEmail,
  SignupBeginRequestSocial,
  SignupCompleteRequest,
  SignupCompleteResponse,
  SignupProofResponse,
  SignupVerifyRequest,
  SourceAnchor,
  SuggestedEdit,
  TableExpirationList,
  TableExpirationListQuery,
  TableExpirationView,
  TenantDefaultRetention,
  TraceSpanDetailResponse,
  TraceSpansPageRequest,
  TraceSpansPageResponse,
  TrustedIssuerPage,
  TrustedIssuerQuery,
  TrustedIssuerView,
  UpdateAnalyticsAssetRequest,
  UpdateOperatorConnectionRequest,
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
 * Execute one same-origin fetch, surfacing abort, network failure, server
 * problems, unexpected 2xx status codes, and malformed JSON bodies distinctly.
 */
async function sendSameOrigin(
  method: RequestMethod,
  path: string,
  expectedStatus: number,
  options: { body?: unknown; signal?: AbortSignal; expectEmpty?: boolean } = {},
): Promise<unknown> {
  let response: Response;
  try {
    response = await fetch(path, {
      method,
      credentials: 'same-origin',
      headers:
        options.body === undefined
          ? { accept: 'application/json' }
          : { accept: 'application/json', 'content-type': 'application/json' },
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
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
    parsed = JSON.parse(rawText);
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

/** Narrow a fetched `Card` envelope to `VerifierSpec` inside the single HTTP decode boundary. */
export function narrowVerifierSpec(card: GetCardResponse['card']): VerifierSpec | null {
  if (card.kind !== 'Verifier' || !isRecord(card.spec)) return null;
  return card.spec as unknown as VerifierSpec;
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
