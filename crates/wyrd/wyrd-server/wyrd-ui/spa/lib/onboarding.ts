/**
 * Single browser owner of workspace creation, email proofs, discovery,
 * recovery contacts, and entry validation helpers. All network calls flow
 * through `@spa/lib/http` using generated `wyrd-spec` contracts.
 */
import type {
  DiscoveredWorkspace,
  DiscoveryPage,
  SignupCompleteRequest,
  SignupProofResponse,
  SocialProvider,
  WyrdErrorCode,
} from '@spa/generated/contracts';
import {
  getDiscoveryPage,
  getSignupProof,
  postContactRequest,
  postContactVerify,
  postDiscoveryRequest,
  postDiscoveryVerify,
  postEmailSignupBegin,
  postSignupComplete,
  postSignupVerify,
  postSocialSignupBegin,
} from './http';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from './problems';

export type { DiscoveredWorkspace, DiscoveryPage, SignupProofResponse, SocialProvider };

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

/** Local display state for one known onboarding refusal; codes are constrained to `WyrdErrorCode`. */
function notice(
  status: number,
  title: string,
  remediation: string,
  code?: WyrdErrorCode,
): ShownProblem {
  return code ? { status, code, title, remediation } : { status, title, remediation };
}

/** Display names of the shared sign-in providers. */
export const PROVIDERS: Record<SocialProvider, string> = { google: 'Google', github: 'GitHub' };

/** The refusals the onboarding pages explain in their own words. */
export const PROBLEMS = {
  failed: notice(
    401,
    'Sign-in was not confirmed',
    'The provider did not confirm who you are, so no workspace was created. Try again.',
  ),
  taken: notice(
    409,
    'That URL is already taken',
    'Choose a different URL slug and create the workspace again.',
    'WYRD_SPEC_409_CONFLICT',
  ),
  limit: notice(
    403,
    'Workspace limit reached',
    'This account already owns the maximum number of workspaces. Sign in to an existing workspace, or contact the operator to raise the limit.',
    'WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT',
  ),
  challenge: notice(
    403,
    'Challenge not passed',
    'Complete the challenge below, then create the workspace again.',
    'WYRD_AUTH_403_SIGNUP_CHALLENGE',
  ),
  disabled: notice(
    401,
    'Workspace signup is no longer available',
    'The operator turned off signup, or this sign-in method, after you started. No workspace was created.',
    'WYRD_AUTH_401_INVALID_TOKEN',
  ),
  expired: notice(
    400,
    'This signup expired',
    'Start again to confirm who you are, then name your workspace.',
    'WYRD_AUTH_400_INVALID_STATE',
  ),
  contact: notice(
    409,
    'Confirm an email address to continue',
    'GitHub did not share a verified email address. Confirm one by email; you still sign in with GitHub and set no password.',
    'WYRD_SPEC_409_CONFLICT',
  ),
  contactNoMail: notice(
    409,
    'GitHub did not share a verified email address',
    'This deployment cannot send email, so this account cannot create a workspace. Verify an email address at GitHub, then start again.',
    'WYRD_SPEC_409_CONFLICT',
  ),
  created: notice(
    409,
    'This signup already created a workspace',
    'Sign in to the workspace it created from that workspace’s sign-in page.',
    'WYRD_SPEC_409_CONFLICT',
  ),
  proofInvalid: notice(
    401,
    'This link was not accepted',
    'Each link works once, and only in the browser that asked for it. Open the newest message in that browser, or start again.',
    'WYRD_AUTH_401_ONE_TIME_CODE_INVALID',
  ),
  readExpired: notice(
    400,
    'This list expired',
    'The list stays readable for five minutes. Request a new link to see it again.',
    'WYRD_AUTH_400_INVALID_STATE',
  ),
  discoveryOff: notice(
    403,
    'Finding workspaces by email is not available',
    'This deployment does not send email. Use a saved workspace URL, an invitation link, or ask your administrator.',
    'WYRD_AUTH_403_METHOD_UNAVAILABLE',
  ),
  proofExpired: notice(
    400,
    'This link expired',
    'Links last fifteen minutes. Start again to get a new one.',
    'WYRD_AUTH_400_INVALID_STATE',
  ),
  recent: notice(
    403,
    'Sign in again first',
    'Changing your recovery email needs a password or provider sign-in from the last five minutes.',
    'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED',
  ),
  contactOff: notice(
    403,
    'Recovery email is not available',
    'This deployment does not send email. An administrator can still issue you a reset code.',
    'WYRD_AUTH_403_METHOD_UNAVAILABLE',
  ),
  signedOut: notice(
    401,
    'You are signed out',
    'Sign in to this workspace in this browser, then open the link again.',
    'WYRD_AUTH_401_INVALID_TOKEN',
  ),
  resetCode: notice(
    401,
    'Reset code not accepted',
    'A code works once, for fifteen minutes, and a newer request replaces it. Request a new code, or ask an administrator for one.',
    'WYRD_AUTH_401_ONE_TIME_CODE_INVALID',
  ),
  resetOff: notice(
    403,
    'Password reset is not available',
    'This workspace does not offer password sign-in. Sign in with SSO from the sign-in page.',
    'WYRD_AUTH_403_METHOD_UNAVAILABLE',
  ),
  unavailable: notice(
    502,
    'Upstream dependency failed',
    'Please try again later.',
    'WYRD_SPEC_502_UPSTREAM_FAILURE',
  ),
} as const;

/** Throttle titles by server code; Entry tells the person when to retry. */
const THROTTLES: Partial<Record<WyrdErrorCode, string>> = {
  WYRD_AUTH_429_SIGNUP_ATTEMPTS: 'Too many workspace signups',
  WYRD_AUTH_429_EMAIL_ATTEMPTS: 'Too many email requests',
  WYRD_AUTH_429_PASSWORD_ATTEMPTS: 'Too many reset requests',
};

/**
 * Map a transport `SpaHttpError` to the onboarding display state: `known` when
 * it matches a specific server code, a throttle carrying its retry details,
 * the server's own public title and remediation for another 4xx, a local
 * browser failure display for network/malformed/aborted errors, else unavailable.
 */
export function refusal(
  cause: unknown,
  known: Partial<Record<WyrdErrorCode, ShownProblem>> = {},
): ShownProblem {
  if (!(cause instanceof SpaHttpError)) return localFailureDisplay('network');
  if (cause.kind === 'aborted' || cause.kind === 'network' || cause.kind === 'malformed') {
    return cause.problem;
  }
  const server = cause.serverProblem;
  const code = server?.code as WyrdErrorCode | undefined;
  if (code && known[code]) return known[code];
  if (code && THROTTLES[code]) {
    return {
      status: 429,
      code,
      title: THROTTLES[code],
      remediation: '',
      details: server?.details,
    };
  }
  if (cause.status >= 400 && cause.status < 500 && server) {
    return {
      status: cause.status,
      code: server.code,
      title: server.title,
      remediation: server.remediation,
      detail: server.detail,
      details: server.details,
    };
  }
  return PROBLEMS.unavailable;
}

/** The refusals of a pasted or linked email proof. */
export const PROOF_REFUSALS: Partial<Record<WyrdErrorCode, ShownProblem>> = {
  WYRD_AUTH_401_ONE_TIME_CODE_INVALID: PROBLEMS.proofInvalid,
  WYRD_AUTH_400_INVALID_STATE: PROBLEMS.proofExpired,
};

/**
 * POST a signup email's proof from this browser. Answers null once Rust
 * holds the proof (and set the completion cookie), else the problem to show.
 */
export async function verifySignup(proof: string): Promise<ShownProblem | null> {
  try {
    await postSignupVerify({ proof });
    return null;
  } catch (cause) {
    return refusal(cause, PROOF_REFUSALS);
  }
}

/** Start email-based workspace signup. Answers `null` on `202`, else the refusal problem. */
export async function startEmailSignup(email: string): Promise<ShownProblem | null> {
  try {
    await postEmailSignupBegin({ method: 'email', email: email.trim() });
    return null;
  } catch (cause) {
    return refusal(cause);
  }
}

/** Start social-provider workspace signup. Answers the redirect URL or the refusal problem. */
export async function startSocialSignup(
  provider: SocialProvider,
): Promise<{ url: string } | { problem: ShownProblem }> {
  try {
    const response = await postSocialSignupBegin({ method: 'social', provider });
    return { url: response.authorization_url };
  } catch (cause) {
    return { problem: refusal(cause) };
  }
}

/** Inspect the initiating browser's live signup proof (throws `SpaHttpError` for Query). */
export async function fetchSignupProof(signal?: AbortSignal): Promise<SignupProofResponse> {
  try {
    return await getSignupProof(signal);
  } catch (cause) {
    if (cause instanceof SpaHttpError && cause.status === 401) {
      throw new SpaHttpError(401, PROBLEMS.expired, 'client', cause.serverProblem);
    }
    throw cause;
  }
}

/** Map a refused `/auth/signup/complete` error to its display state and optional interrupted-attempt slug. */
export function resolveCompletionRefusal(
  cause: unknown,
  mail: boolean,
): { problem: ShownProblem; resumeSlug?: string } {
  if (cause instanceof SpaHttpError && cause.status === 409) {
    const rawDetails = cause.serverProblem?.details;
    const details =
      typeof rawDetails === 'object' && rawDetails !== null && !Array.isArray(rawDetails)
        ? (rawDetails as { reason?: unknown; field?: unknown; tenant?: unknown })
        : {};
    if (details.reason === 'contact_required') {
      return { problem: mail ? PROBLEMS.contact : PROBLEMS.contactNoMail };
    }
    if (details.reason === 'workspace_created') {
      return { problem: PROBLEMS.created };
    }
    return {
      problem: PROBLEMS.taken,
      resumeSlug:
        details.field === 'slug' && typeof details.tenant === 'string' ? details.tenant : undefined,
    };
  }
  return {
    problem: refusal(cause, {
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
): Promise<{ tenant: string } | { problem: ShownProblem; resumeSlug?: string }> {
  const payload: SignupCompleteRequest = {
    slug: input.slug,
    display_name: input.displayName.trim(),
    ...(input.localCredentials
      ? {
          local_credentials: {
            username: input.localCredentials.username.trim(),
            password: input.localCredentials.password,
          },
        }
      : {}),
    ...(input.challengeToken ? { challenge_token: input.challengeToken } : {}),
  };
  try {
    const completed = await postSignupComplete(payload);
    return { tenant: completed.tenant };
  } catch (cause) {
    return resolveCompletionRefusal(cause, mail);
  }
}

/** Request a generic non-enumerating workspace discovery email. Answers `null` on `202`. */
export async function requestWorkspaceDiscovery(email: string): Promise<ShownProblem | null> {
  try {
    await postDiscoveryRequest({ email: email.trim() });
    return null;
  } catch (cause) {
    return refusal(cause, { WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.discoveryOff });
  }
}

/** Verify a workspace discovery proof and return the first generated `DiscoveryPage`. */
export async function verifyWorkspaceDiscovery(
  proof: string,
): Promise<DiscoveryPage | { problem: ShownProblem }> {
  try {
    return await postDiscoveryVerify({ proof });
  } catch (cause) {
    return { problem: refusal(cause, PROOF_REFUSALS) };
  }
}

/** Fetch the next workspace discovery page using the read cookie's cursor (throws `SpaHttpError` for Query). */
export async function fetchDiscoveryPage(
  cursor: string,
  signal?: AbortSignal,
): Promise<DiscoveryPage> {
  try {
    return await getDiscoveryPage({ cursor }, signal);
  } catch (cause) {
    if (cause instanceof SpaHttpError && cause.serverProblem?.code === 'WYRD_AUTH_400_INVALID_STATE') {
      throw new SpaHttpError(400, PROBLEMS.readExpired, 'client', cause.serverProblem);
    }
    throw cause;
  }
}

/** Request recovery-email verification for `tenant`. Answers `{ ok: true }`, `{ unauthenticated: true }`, or `{ problem }`. */
export async function requestContactVerification(
  tenant: string,
  email: string,
): Promise<{ ok: true } | { unauthenticated: true } | { problem: ShownProblem }> {
  try {
    await postContactRequest({ tenant, email: email.trim() });
    return { ok: true };
  } catch (cause) {
    if (cause instanceof SpaHttpError && cause.status === 401) {
      return { unauthenticated: true };
    }
    return {
      problem: refusal(cause, {
        WYRD_AUTH_403_RECENT_LOGIN_REQUIRED: PROBLEMS.recent,
        WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.contactOff,
        WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut,
      }),
    };
  }
}

/** Verify a recovery-email contact proof for `tenant`. Answers `null` on `204`. */
export async function verifyContactProof(
  tenant: string,
  proof: string,
): Promise<ShownProblem | null> {
  try {
    await postContactVerify({ tenant, proof });
    return null;
  } catch (cause) {
    return refusal(cause, { ...PROOF_REFUSALS, WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut });
  }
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
