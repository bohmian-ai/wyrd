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
  BrowserLoginRequest,
  BrowserLoginResponse,
  BrowserLogoutRequest,
  BrowserSessionQuery,
  BrowserSessionView,
  BrowserSessionsResponse,
  ContactRequest,
  ContactVerifyRequest,
  CreateUserCredentialRequest,
  CredentialListQuery,
  CredentialListResponse,
  CurrentUserProfile,
  DiscoveryPage,
  DiscoveryQuery,
  DiscoveryRequest,
  DiscoveryVerifyRequest,
  IssuedCredential,
  LoginMethodsQuery,
  LoginMethodsResponse,
  PasswordChangeRequest,
  PasswordLoginRequest,
  PasswordResetCodeRequest,
  PasswordResetRequest,
  PasswordSignupRequest,
  ProofStatusResponse,
  SignupBeginRequestEmail,
  SignupBeginRequestSocial,
  SignupCompleteRequest,
  SignupCompleteResponse,
  SignupProofResponse,
  SignupVerifyRequest,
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

type RequestMethod = 'GET' | 'POST' | 'PUT' | 'DELETE';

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
export async function postBrowserLogin(body: BrowserLoginRequest): Promise<BrowserLoginResponse> {
  return decodeBrowserLogin(await sendSameOrigin('POST', '/auth/browser/login', 200, { body }), 200);
}

/** `POST /auth/browser/logout` (204). */
export async function postBrowserLogout(body: BrowserLogoutRequest): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/logout', 204, { body, expectEmpty: true });
}

/** `POST /auth/browser/password/login` (200). */
export async function postPasswordLogin(body: PasswordLoginRequest): Promise<BrowserSessionView> {
  return decodeBrowserSessionView(
    await sendSameOrigin('POST', '/auth/browser/password/login', 200, { body }),
    200,
  );
}

/** `POST /auth/browser/password/signup` (201). */
export async function postPasswordSignup(body: PasswordSignupRequest): Promise<BrowserSessionView> {
  return decodeBrowserSessionView(
    await sendSameOrigin('POST', '/auth/browser/password/signup', 201, { body }),
    201,
  );
}

/** `POST /auth/browser/password/change` (204). */
export async function postPasswordChange(body: PasswordChangeRequest): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/password/change', 204, { body, expectEmpty: true });
}

/** `POST /auth/browser/password/reset/request` (202). */
export async function postPasswordResetRequest(
  body: PasswordResetCodeRequest,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/password/reset/request', 202, { body }),
    202,
  );
}

/** `POST /auth/browser/password/reset` (204). */
export async function postPasswordReset(body: PasswordResetRequest): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/password/reset', 204, { body, expectEmpty: true });
}

/** `POST /auth/signup` with `method: "email"` (202). */
export async function postEmailSignupBegin(
  body: SignupBeginRequestEmail,
): Promise<ProofStatusResponse> {
  return decodeProofStatus(await sendSameOrigin('POST', '/auth/signup', 202, { body }), 202);
}

/** `POST /auth/signup` with `method: "social"` (200). */
export async function postSocialSignupBegin(
  body: SignupBeginRequestSocial,
): Promise<BrowserLoginResponse> {
  return decodeBrowserLogin(await sendSameOrigin('POST', '/auth/signup', 200, { body }), 200);
}

/** `POST /auth/signup/verify` (200). */
export async function postSignupVerify(body: SignupVerifyRequest): Promise<ProofStatusResponse> {
  return decodeProofStatus(await sendSameOrigin('POST', '/auth/signup/verify', 200, { body }), 200);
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
): Promise<SignupCompleteResponse> {
  const raw = expectObject(await sendSameOrigin('POST', '/auth/signup/complete', 200, { body }), 200);
  if (typeof raw.tenant !== 'string') malformed(200);
  return raw as unknown as SignupCompleteResponse;
}

/** `POST /auth/browser/workspaces/request` (202). */
export async function postDiscoveryRequest(body: DiscoveryRequest): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/workspaces/request', 202, { body }),
    202,
  );
}

/** `POST /auth/browser/workspaces/verify` (200). */
export async function postDiscoveryVerify(body: DiscoveryVerifyRequest): Promise<DiscoveryPage> {
  return decodeDiscoveryPage(
    await sendSameOrigin('POST', '/auth/browser/workspaces/verify', 200, { body }),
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
export async function postContactRequest(body: ContactRequest): Promise<ProofStatusResponse> {
  return decodeProofStatus(
    await sendSameOrigin('POST', '/auth/browser/email/request', 202, { body }),
    202,
  );
}

/** `POST /auth/browser/email/verify` (204). */
export async function postContactVerify(body: ContactVerifyRequest): Promise<void> {
  await sendSameOrigin('POST', '/auth/browser/email/verify', 204, { body, expectEmpty: true });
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
): Promise<IssuedCredential> {
  const path = `/v1/tenants/${encodeURIComponent(tenantKey)}${principalCredentialsBasePath(principalId)}`;
  const raw = expectObject(await sendSameOrigin('POST', path, 200, { body }), 200);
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
): Promise<void> {
  const path = `/v1/tenants/${encodeURIComponent(tenantKey)}${credentialItemPath(principalId, credentialId)}`;
  await sendSameOrigin('DELETE', path, 204, { expectEmpty: true });
}
