/**
 * Browser-side helpers for the onboarding pages: workspace creation, email
 * proofs, discovery and recovery contacts. These pages call the browser's
 * `/auth/*` leg from the page itself, because Rust scopes each flow cookie to
 * its `/auth/*` path and the BFF only forwards it; Rust judges every answer.
 * The wording here is the approved mock's; codes are the server's.
 */
import type { SocialProvider } from './browser-contracts';
import type { WyrdProblem } from './problems';

/** The part of Cloudflare's explicit-render Turnstile API the signup page uses. */
export type Turnstile = {
  render(element: HTMLElement, options: Record<string, unknown>): string | undefined;
  reset(widget: string): void;
  remove(widget: string): void;
};

/** Turnstile's script; `render=explicit` leaves rendering to the page. */
const TURNSTILE_SCRIPT = 'https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit';

/** The one in-flight or finished script load; a failed load is forgotten so a later call retries. */
let loading: Promise<Turnstile> | undefined;

/** Cloudflare's Turnstile API, loading its script at most once at a time. */
export function turnstile(): Promise<Turnstile> {
  const loaded = (globalThis as { turnstile?: Turnstile }).turnstile;
  if (loaded) return Promise.resolve(loaded);
  loading ??= new Promise<Turnstile>((resolve, reject) => {
    const script = document.createElement('script');
    script.src = TURNSTILE_SCRIPT;
    script.async = true;
    script.onload = () => resolve((globalThis as { turnstile?: Turnstile }).turnstile as Turnstile);
    script.onerror = () => {
      script.remove();
      loading = undefined;
      reject(new Error('the Turnstile script did not load'));
    };
    document.head.append(script);
  });
  return loading;
}

/** One `/auth/*` answer: its status and parsed JSON body, if any. */
export type AuthAnswer = { status: number; body: Record<string, unknown> | null };

/**
 * GET `path`, or POST `body` to it as JSON, on this origin. A network
 * failure answers 503 so the page shows the unavailable state; an aborted
 * request answers status 0 with `AbortError` semantics so callers can ignore it.
 */
export async function auth(path: string, body?: unknown, signal?: AbortSignal): Promise<AuthAnswer> {
  try {
    const response = await fetch(path, {
      method: body === undefined ? 'GET' : 'POST',
      headers: body === undefined ? {} : { 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal,
    });
    return { status: response.status, body: await response.json().catch(() => null) };
  } catch (cause) {
    if (typeof cause === 'object' && cause !== null && 'name' in cause && (cause as { name?: unknown }).name === 'AbortError') {
      return { status: 0, body: { code: 'ABORTED', title: 'Request cancelled' } };
    }
    return { status: 503, body: null };
  }
}

/** A problem in the mock's words for one server code. */
function worded(status: number, code: string, title: string, remediation: string): WyrdProblem {
  return { type: 'about:blank', status, code, title, remediation, detail: '', details: null };
}

/** Display names of the shared sign-in providers. */
export const PROVIDERS: Record<string, string> = { google: 'Google', github: 'GitHub' };

/** The refusals the onboarding pages explain in their own words. */
export const PROBLEMS = {
  failed: worded(401, '', 'Sign-in was not confirmed', 'The provider did not confirm who you are, so no workspace was created. Try again.'),
  taken: worded(409, 'WYRD_SPEC_409_CONFLICT', 'That URL is already taken', 'Choose a different URL slug and create the workspace again.'),
  limit: worded(403, 'WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT', 'Workspace limit reached', 'This account already owns the maximum number of workspaces. Sign in to an existing workspace, or contact the operator to raise the limit.'),
  challenge: worded(403, 'WYRD_AUTH_403_SIGNUP_CHALLENGE', 'Challenge not passed', 'Complete the challenge below, then create the workspace again.'),
  disabled: worded(401, 'WYRD_AUTH_401_INVALID_TOKEN', 'Workspace signup is no longer available', 'The operator turned off signup, or this sign-in method, after you started. No workspace was created.'),
  expired: worded(400, 'WYRD_AUTH_400_INVALID_STATE', 'This signup expired', 'Start again to confirm who you are, then name your workspace.'),
  contact: worded(409, 'WYRD_SPEC_409_CONFLICT', 'Confirm an email address to continue', 'GitHub did not share a verified email address. Confirm one by email; you still sign in with GitHub and set no password.'),
  contactNoMail: worded(409, 'WYRD_SPEC_409_CONFLICT', 'GitHub did not share a verified email address', 'This deployment cannot send email, so this account cannot create a workspace. Verify an email address at GitHub, then start again.'),
  created: worded(409, 'WYRD_SPEC_409_CONFLICT', 'This signup already created a workspace', 'Sign in to the workspace it created from that workspace’s sign-in page.'),
  proofInvalid: worded(401, 'WYRD_AUTH_401_ONE_TIME_CODE_INVALID', 'This link was not accepted', 'Each link works once, and only in the browser that asked for it. Open the newest message in that browser, or start again.'),
  readExpired: worded(400, 'WYRD_AUTH_400_INVALID_STATE', 'This list expired', 'The list stays readable for five minutes. Request a new link to see it again.'),
  discoveryOff: worded(403, 'WYRD_AUTH_403_METHOD_UNAVAILABLE', 'Finding workspaces by email is not available', 'This deployment does not send email. Use a saved workspace URL, an invitation link, or ask your administrator.'),
  proofExpired: worded(400, 'WYRD_AUTH_400_INVALID_STATE', 'This link expired', 'Links last fifteen minutes. Start again to get a new one.'),
  recent: worded(403, 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED', 'Sign in again first', 'Changing your recovery email needs a password or provider sign-in from the last five minutes.'),
  contactOff: worded(403, 'WYRD_AUTH_403_METHOD_UNAVAILABLE', 'Recovery email is not available', 'This deployment does not send email. An administrator can still issue you a reset code.'),
  signedOut: worded(401, 'WYRD_AUTH_401_INVALID_TOKEN', 'You are signed out', 'Sign in to this workspace in this browser, then open the link again.'),
  resetCode: worded(401, 'WYRD_AUTH_401_ONE_TIME_CODE_INVALID', 'Reset code not accepted', 'A code works once, for fifteen minutes, and a newer request replaces it. Request a new code, or ask an administrator for one.'),
  resetOff: worded(403, 'WYRD_AUTH_403_METHOD_UNAVAILABLE', 'Password reset is not available', 'This workspace does not offer password sign-in. Sign in with SSO from the sign-in page.'),
  unavailable: worded(502, 'WYRD_SPEC_502_UPSTREAM_FAILURE', 'Upstream dependency failed', 'Please try again later.')
};

/** Throttle titles by server code; Entry tells the person when to retry. */
const THROTTLES: Record<string, string> = {
  WYRD_AUTH_429_SIGNUP_ATTEMPTS: 'Too many workspace signups',
  WYRD_AUTH_429_EMAIL_ATTEMPTS: 'Too many email requests',
  WYRD_AUTH_429_PASSWORD_ATTEMPTS: 'Too many reset requests'
};

/**
 * The problem a refused answer shows: `known` when it names the server's
 * code, a throttle with its wait, the server's own public title and
 * remediation for another 4xx, else the unavailable state.
 */
export function refusal(answer: AuthAnswer, known: Record<string, WyrdProblem> = {}): WyrdProblem {
  const code = typeof answer.body?.code === 'string' ? answer.body.code : '';
  if (known[code]) return known[code];
  if (THROTTLES[code]) {
    const value = worded(429, code, THROTTLES[code], '');
    value.details = answer.body?.details ?? null;
    return value;
  }
  if (answer.status >= 400 && answer.status < 500 && typeof answer.body?.title === 'string')
    return worded(answer.status, code, answer.body.title, String(answer.body.remediation ?? ''));
  return PROBLEMS.unavailable;
}

/**
 * POST a signup email's proof from this browser. Answers null once Rust
 * holds the proof (and set the completion cookie), else the problem to show.
 */
export async function verifySignup(proof: string): Promise<WyrdProblem | null> {
  const answer = await auth('/auth/signup/verify', { proof });
  return answer.status === 200 ? null : refusal(answer, PROOF_REFUSALS);
}

/** The refusals of a pasted or linked email proof. */
export const PROOF_REFUSALS = {
  WYRD_AUTH_401_ONE_TIME_CODE_INVALID: PROBLEMS.proofInvalid,
  WYRD_AUTH_400_INVALID_STATE: PROBLEMS.proofExpired
};

/** One workspace row returned by `/auth/browser/workspaces` discovery endpoints. */
export type DiscoveryWorkspace = {
  readonly tenant: string;
  readonly display_name: string;
  readonly login_url: string;
};

/** One parsed page of workspace discovery results. */
export type DiscoveryPage = {
  readonly workspaces: readonly DiscoveryWorkspace[];
  readonly nextCursor: string | null;
};

/** Parse one page of discovery results from `/auth/browser/workspaces*`. */
export function parseDiscoveryPage(body: Record<string, unknown> | null): DiscoveryPage {
  const workspaces = Array.isArray(body?.workspaces) ? (body.workspaces as DiscoveryWorkspace[]) : [];
  const nextCursor = typeof body?.next_cursor === 'string' ? body.next_cursor : null;
  return { workspaces, nextCursor };
}

/** Start email-based workspace signup. Answers `null` on `202`, else the refusal problem. */
export async function startEmailSignup(email: string): Promise<WyrdProblem | null> {
  const answer = await auth('/auth/signup', { method: 'email', email: email.trim() });
  return answer.status === 202 ? null : refusal(answer);
}

/** Start social-provider workspace signup. Answers the redirect URL or the refusal problem. */
export async function startSocialSignup(provider: SocialProvider): Promise<{ url: string } | { problem: WyrdProblem }> {
  const answer = await auth('/auth/signup', { method: 'social', provider });
  const target = answer.body?.authorization_url;
  if (answer.status === 200 && typeof target === 'string') return { url: target };
  return { problem: refusal(answer) };
}

/** Inspect the initiating browser's live signup proof. */
export async function readSignupProof(signal?: AbortSignal): Promise<{ method: string } | { problem: WyrdProblem }> {
  const answer = await auth('/auth/signup/proof', undefined, signal);
  if (answer.status === 0) return { problem: worded(0, '', 'Request cancelled', '') };
  if (answer.status === 200 && typeof answer.body?.method === 'string') return { method: answer.body.method };
  return { problem: answer.status === 401 ? PROBLEMS.expired : refusal(answer) };
}

/** Map a refused `/auth/signup/complete` answer to its problem and optional interrupted-attempt slug. */
export function resolveCompletionRefusal(answer: AuthAnswer, mail: boolean): { problem: WyrdProblem; resumeSlug?: string } {
  const details = (answer.body?.details ?? {}) as { reason?: string; field?: string; tenant?: string };
  if (answer.status === 409) {
    if (details.reason === 'contact_required') return { problem: mail ? PROBLEMS.contact : PROBLEMS.contactNoMail };
    if (details.reason === 'workspace_created') return { problem: PROBLEMS.created };
    return {
      problem: PROBLEMS.taken,
      resumeSlug: details.field === 'slug' && details.tenant ? details.tenant : undefined,
    };
  }
  return {
    problem: refusal(answer, {
      WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT: PROBLEMS.limit,
      WYRD_AUTH_403_SIGNUP_CHALLENGE: PROBLEMS.challenge,
      WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.disabled,
      WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.disabled,
      WYRD_AUTH_400_INVALID_STATE: PROBLEMS.expired,
    }),
  };
}

/** Complete workspace creation from the initiating browser's live proof. */
export async function completeWorkspaceSignup(
  input: {
    slug: string;
    displayName: string;
    localCredentials?: { username: string; password: string };
    challengeToken?: string;
  },
  mail: boolean,
): Promise<{ tenant: string } | { problem: WyrdProblem; resumeSlug?: string }> {
  const answer = await auth('/auth/signup/complete', {
    slug: input.slug,
    display_name: input.displayName.trim(),
    ...(input.localCredentials ? { local_credentials: { username: input.localCredentials.username.trim(), password: input.localCredentials.password } } : {}),
    ...(input.challengeToken ? { challenge_token: input.challengeToken } : {}),
  });
  if (answer.status === 200) {
    return { tenant: String(answer.body?.tenant ?? input.slug) };
  }
  return resolveCompletionRefusal(answer, mail);
}

/** Request a generic non-enumerating workspace discovery email. Answers `null` on `202`. */
export async function requestWorkspaceDiscovery(email: string): Promise<WyrdProblem | null> {
  const answer = await auth('/auth/browser/workspaces/request', { email: email.trim() });
  return answer.status === 202 ? null : refusal(answer, { WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.discoveryOff });
}

/** Verify a workspace discovery proof and return the first page of workspaces. */
export async function verifyWorkspaceDiscovery(proof: string): Promise<DiscoveryPage | { problem: WyrdProblem }> {
  const answer = await auth('/auth/browser/workspaces/verify', { proof });
  if (answer.status !== 200) return { problem: refusal(answer, PROOF_REFUSALS) };
  return parseDiscoveryPage(answer.body);
}

/** Fetch the next workspace discovery page using the read cookie's cursor. */
export async function loadMoreWorkspaces(cursor: string, signal?: AbortSignal): Promise<DiscoveryPage | { problem: WyrdProblem }> {
  const answer = await auth(`/auth/browser/workspaces?cursor=${encodeURIComponent(cursor)}`, undefined, signal);
  if (answer.status === 0) return { problem: worded(0, '', 'Request cancelled', '') };
  if (answer.status !== 200) return { problem: refusal(answer, { WYRD_AUTH_400_INVALID_STATE: PROBLEMS.readExpired }) };
  return parseDiscoveryPage(answer.body);
}

/** Verify a recovery-email contact proof for `tenant`. Answers `null` on `204`. */
export async function verifyContactProof(tenant: string, proof: string): Promise<WyrdProblem | null> {
  const answer = await auth('/auth/browser/email/verify', { tenant, proof });
  if (answer.status === 204) return null;
  return refusal(answer, { ...PROOF_REFUSALS, WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut });
}

/**
 * Open `page` with a pasted code as its proof fragment, exactly as the
 * message's link would, so one page verifies both.
 */
export function openProof(page: string, code: string): void {
  location.assign(`${page}#proof=${encodeURIComponent(code)}`);
}

/** The URL slug a workspace name suggests. */
export function slugify(name: string): string {
  return name
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+/, '')
    .slice(0, 63)
    .replace(/-+$/, '');
}

/** Why `slug` is not a valid URL slug, or '' when it is. */
export function slugError(slug: string): string {
  if (!slug) return 'Enter a URL slug.';
  if (/[^a-z0-9-]/.test(slug)) return 'Use only lowercase letters, digits and hyphens.';
  if (slug.startsWith('-') || slug.endsWith('-')) return 'Start and end with a letter or digit, not a hyphen.';
  if (slug.length < 3) return 'Use at least 3 characters.';
  if (slug.length > 63) return 'Use at most 63 characters.';
  return '';
}

/** The password policy every local password path shares: 15–128 characters after NFC. */
export function passwordError(password: string): string {
  const length = [...password.normalize('NFC')].length;
  return length < 15 || length > 128 ? 'Use 15 to 128 characters.' : '';
}

/** An address the server would parse; the server stays the judge. */
export function emailError(email: string): string {
  return /^[^\s@]+@[^\s@]+$/.test(email.trim()) ? '' : 'Enter an email address.';
}
