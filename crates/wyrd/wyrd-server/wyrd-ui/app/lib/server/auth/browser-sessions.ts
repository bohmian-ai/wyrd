import type { CookieJar } from '../http';
import { WyrdClient } from 'wyrd-ai';
import { serverUrl, stateSource } from '../upstream';
import { upstreamProblem } from '../problem';
import { reject, type SessionMetadata, type TenantContext } from './session';

/** A shared social sign-in provider. */
export type SocialProvider = 'google' | 'github';

/** The sign-in methods `GET /auth/browser/methods` allows. */
export type LoginMethods = {
  password: boolean;
  company_sso: boolean;
  providers: SocialProvider[];
  signup: boolean;
  local_signup: boolean;
  email_discovery: boolean;
  password_reset: boolean;
  email_verification_required: boolean;
  signup_providers: SocialProvider[];
  /** The configured signup challenge's public Turnstile site key; absent without one. */
  signup_challenge_site_key?: string;
};

const sessionPrefix = 'wyrd_session_';
const tenantKeyPattern = /^[a-z0-9][a-z0-9_-]{0,62}$/;

/** The server's safe metadata of one live tenant browser session (`BrowserSessionView`). */
type View = {
  tenant: string;
  tenant_id: string;
  tenant_name: string;
  principal_id: string;
  username: string | null;
  permissions: string[];
  expires_at: string;
};

type Call = { method: 'GET' | 'POST' | 'PUT' | 'DELETE'; cookie?: string; body?: unknown; signal?: AbortSignal };

/**
 * Call one Rust `/auth/browser/*`, `/platform/*` or `/v1/tenants/{tenantKey}` operation server to server as the
 * browser at `url`: the trusted public origin goes as `Origin` and the
 * forwarded host and scheme, the visitor's address as `stateSource` states it,
 * and only the cookie the caller selected is sent.
 * An unreachable server, or one past `signal`, is the stable `upstream` problem.
 */
export async function call(path: string, url: URL, { method, cookie, body, signal }: Call): Promise<Response> {
  const headers = new Headers({
    origin: url.origin,
    'x-forwarded-host': url.host,
    'x-forwarded-proto': url.protocol.slice(0, -1),
    ...(cookie ? { cookie } : {}),
    ...(body === undefined ? {} : { 'content-type': 'application/json' })
  });
  stateSource(headers);
  try {
    return await fetch(new URL(path, serverUrl()), {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      redirect: 'manual',
      signal: signal ? AbortSignal.any([signal, AbortSignal.timeout(30_000)]) : AbortSignal.timeout(30_000)
    });
  } catch {
    reject('upstream');
  }
}

/** Refuse with the safe problem a non-2xx Wyrd answer maps to. */
export async function refuse(response: Response): Promise<never> {
  reject(await upstreamProblem(response));
}

/**
 * Apply every `Set-Cookie` the server answered to the browser's cookie jar
 * with the server's own attributes; a `Max-Age=0` cookie is deleted. The
 * cookie values are the server's and are never inspected here.
 */
export function relayCookies(response: Response, cookies: CookieJar): void {
  for (const header of response.headers.getSetCookie()) {
    const [pair, ...attributes] = header.split(';').map((part) => part.trim());
    const split = pair.indexOf('=');
    if (split <= 0) continue;
    const name = pair.slice(0, split);
    const value = pair.slice(split + 1);
    const options: Parameters<CookieJar['set']>[2] = {
      path: '/',
      httpOnly: false,
      secure: false,
      encode: (raw: string) => raw
    };
    let maxAge: number | undefined;
    for (const attribute of attributes) {
      const [key, setting = ''] = attribute.split('=');
      switch (key.toLowerCase()) {
        case 'path':
          options.path = setting;
          break;
        case 'max-age':
          maxAge = Number(setting);
          break;
        case 'httponly':
          options.httpOnly = true;
          break;
        case 'secure':
          options.secure = true;
          break;
        case 'samesite':
          options.sameSite = setting.toLowerCase() as 'lax' | 'strict' | 'none';
          break;
      }
    }
    if (maxAge === 0) cookies.delete(name, options);
    else cookies.set(name, value, { ...options, maxAge });
  }
}

/**
 * One signed-in tenant session of this request. The session cookie value
 * stays in a private field: the object cannot be serialized into page data.
 */
export class BrowserSession {
  readonly #cookie: string;
  readonly #url: URL;

  /** `cookie` is the tenant's `name=value` session cookie; `url` the browser's request URL. */
  constructor(
    readonly tenantKey: string,
    view: View,
    cookie: string,
    url: URL
  ) {
    this.#cookie = cookie;
    this.#url = url;
    this.tenantName = view.tenant_name;
    this.principalId = view.principal_id;
    this.name = view.username ?? view.principal_id;
    this.tenantId = view.tenant_id;
    this.permissions = view.permissions;
    this.expiresAt = Date.parse(view.expires_at);
  }

  readonly tenantName: string;
  readonly principalId: string;
  /** The local username, else the principal id. */
  readonly name: string;
  readonly tenantId: string;
  readonly permissions: string[];
  readonly expiresAt: number;

  /** Tenant context from the server's session metadata; the UI maps no roles. */
  context(): TenantContext {
    return {
      tenant: {
        key: this.tenantKey,
        name: this.tenantName,
        tenantId: this.tenantId,
        permissions: this.permissions
      },
      subject: { id: this.principalId, name: this.name },
      permissions: this.permissions
    };
  }

  /**
   * Call a tenant product operation as this session's principal with only
   * this tenant's session cookie and the trusted origin; the server
   * authorizes every call. `path` is relative to the tenant's
   * `/v1/tenants/{tenantKey}` mount, such as `/cards`.
   * Aborting `signal` closes the request, so the server stops its work.
   */
  api(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<Response> {
    return call(`/v1/tenants/${encodeURIComponent(this.tenantKey)}${path}`, this.#url, {
      method: method as Call['method'],
      cookie: this.#cookie,
      body,
      signal
    });
  }

  /**
   * An SDK client acting as this session: the Rust client forwards only this
   * tenant's session cookie and the trusted origin, so the server authorizes
   * every read exactly as it does this session's tenant product calls.
   */
  client(): WyrdClient {
    return WyrdClient.forBrowserSession({ serverUrl: serverUrl(), cookie: this.#cookie, origin: this.#url.origin });
  }
}

/**
 * The BFF's projection of Rust-owned browser sessions. Rust creates,
 * resolves, and revokes every session and sets every cookie; this class only
 * calls the `/auth/browser/*` operations server to server for the browser and
 * relays the cookies they answer. It holds no tokens, no secrets, and no
 * cache, so every replica behaves the same.
 */
export class BrowserSessions {
  /** Cookie name for one tenant's session; refuses keys that are not tenant slugs. */
  cookieName(tenantKey: string): string {
    if (!tenantKeyPattern.test(tenantKey)) reject('notFound');
    return sessionPrefix + tenantKey;
  }

  /**
   * Begin a provider sign-in: company SSO, or the shared `provider`, which
   * with `invitationCode` redeems that invitation link. The server sets the
   * login cookie and returns the provider URL.
   */
  async begin(
    tenantKey: string,
    url: URL,
    cookies: CookieJar,
    provider?: SocialProvider,
    invitationCode?: string
  ): Promise<string> {
    this.cookieName(tenantKey);
    const response = await call('/auth/browser/login', url, {
      method: 'POST',
      body: { tenant: tenantKey, provider, invitation_code: invitationCode }
    });
    if (!response.ok) await refuse(response);
    relayCookies(response, cookies);
    const begun = (await response.json()) as { authorization_url: string };
    return begun.authorization_url;
  }

  /**
   * The sign-in methods Rust allows on this tenant's pages, or with no tenant
   * on the deployment's root pages (creation and discovery); rendering only,
   * never enforcement.
   */
  async methods(tenantKey: string | null, url: URL): Promise<LoginMethods> {
    if (tenantKey !== null) this.cookieName(tenantKey);
    const query = tenantKey === null ? '' : `?tenant=${encodeURIComponent(tenantKey)}`;
    const response = await call(`/auth/browser/methods${query}`, url, { method: 'GET' });
    if (!response.ok) await refuse(response);
    return (await response.json()) as LoginMethods;
  }

  /** Recovery sign-in: the server verifies the API key and sets the tenant session cookie. */
  async signInWithApiKey(
    tenantKey: string,
    apiKey: string,
    url: URL,
    cookies: CookieJar
  ): Promise<string> {
    this.cookieName(tenantKey);
    const response = await call('/auth/browser/api-key', url, {
      method: 'POST',
      body: { tenant: tenantKey, api_key: apiKey }
    });
    if (!response.ok) await refuse(response);
    relayCookies(response, cookies);
    return `/t/${encodeURIComponent(tenantKey)}`;
  }

  /**
   * Local password sign-in or invitation signup: the server verifies the
   * password (the BFF never does), creates the session and sets its cookie.
   * `fields` are the typed request's fields besides the tenant.
   */
  async password(
    operation: 'login' | 'signup',
    tenantKey: string,
    fields: Record<string, string>,
    url: URL,
    cookies: CookieJar
  ): Promise<string> {
    this.cookieName(tenantKey);
    const response = await call(`/auth/browser/password/${operation}`, url, {
      method: 'POST',
      body: { tenant: tenantKey, ...fields }
    });
    if (!response.ok) await refuse(response);
    relayCookies(response, cookies);
    return `/t/${encodeURIComponent(tenantKey)}`;
  }

  /** Set a new password with an operator-issued reset code; signs nothing in. */
  /**
   * Ask Rust to mail a reset code to the verified recovery email of
   * `username`; every account gets the same answer, so nothing here says
   * whether one exists.
   */
  async requestReset(tenantKey: string, username: string, url: URL): Promise<void> {
    this.cookieName(tenantKey);
    const response = await call('/auth/browser/password/reset/request', url, {
      method: 'POST',
      body: { tenant: tenantKey, username }
    });
    if (!response.ok) await refuse(response);
  }

  async resetPassword(tenantKey: string, resetCode: string, newPassword: string, url: URL): Promise<void> {
    this.cookieName(tenantKey);
    const response = await call('/auth/browser/password/reset', url, {
      method: 'POST',
      body: { tenant: tenantKey, reset_code: resetCode, new_password: newPassword }
    });
    if (!response.ok) await refuse(response);
  }

  /**
   * Change this session's local password; the server ends every local
   * session of the User and clears this tenant's cookie.
   */
  async changePassword(
    tenantKey: string,
    currentPassword: string,
    newPassword: string,
    url: URL,
    cookies: CookieJar
  ): Promise<void> {
    const name = this.cookieName(tenantKey);
    const value = cookies.get(name);
    const response = await call('/auth/browser/password/change', url, {
      method: 'POST',
      cookie: value ? `${name}=${value}` : undefined,
      body: { tenant: tenantKey, current_password: currentPassword, new_password: newPassword }
    });
    if (!response.ok) await refuse(response);
    relayCookies(response, cookies);
  }

  /**
   * This tenant's session, resolved by the server from this tenant's cookie
   * alone. Returns `null` (and clears the cookie) when there is none or the
   * server says it is not live; a server outage is the `upstream` problem.
   */
  async read(tenantKey: string, url: URL, cookies: CookieJar): Promise<BrowserSession | null> {
    const name = this.cookieName(tenantKey);
    const value = cookies.get(name);
    if (!value) return null;
    const cookie = `${name}=${value}`;
    const response = await call(`/auth/browser/session?tenant=${tenantKey}`, url, {
      method: 'GET',
      cookie
    });
    relayCookies(response, cookies);
    if (response.status === 401) {
      cookies.delete(name, { path: '/' });
      return null;
    }
    if (!response.ok) reject('upstream');
    const { sessions } = (await response.json()) as { sessions: View[] };
    const view = sessions.find((session) => session.tenant === tenantKey);
    if (!view) reject('upstream');
    return new BrowserSession(tenantKey, view, cookie, url);
  }

  /**
   * Sign out of this tenant: the server revokes only this session and clears
   * its cookie. A refusal or outage is reported, so a failed sign-out is
   * never mistaken for a successful one.
   */
  async logout(tenantKey: string, url: URL, cookies: CookieJar): Promise<void> {
    const name = this.cookieName(tenantKey);
    const value = cookies.get(name);
    const response = await call('/auth/browser/logout', url, {
      method: 'POST',
      cookie: value ? `${name}=${value}` : undefined,
      body: { tenant: tenantKey }
    });
    if (!response.ok) await refuse(response);
    relayCookies(response, cookies);
  }

  /** Switch to `target`: its own session when the server still resolves it, else its sign-in. */
  async switch(target: string, url: URL, cookies: CookieJar): Promise<string> {
    const base = `/t/${encodeURIComponent(target)}`;
    return (await this.read(target, url, cookies)) ? base : `${base}/login`;
  }

  /**
   * Safe page metadata from the server's current answer alone: the current
   * tenant plus every other tenant whose session the server still resolves.
   * Every session cookie is presented to the one operation that accepts
   * several; the server clears dead ones. A refusal or outage is reported,
   * and a current tenant missing from the live set is unauthenticated, so an
   * earlier read never stands in for the server's present answer.
   */
  async metadata(session: BrowserSession, url: URL, cookies: CookieJar): Promise<SessionMetadata> {
    const presented = cookies
      .getAll()
      .filter(({ name }) => name.startsWith(sessionPrefix))
      .map(({ name, value }) => `${name}=${value}`)
      .join('; ');
    const response = await call('/auth/browser/session', url, {
      method: 'GET',
      cookie: presented
    });
    relayCookies(response, cookies);
    if (!response.ok) await refuse(response);
    const { sessions } = (await response.json()) as { sessions: View[] };
    const current = sessions.find((view) => view.tenant === session.tenantKey);
    if (!current) reject('unauthenticated');
    return {
      subject: { id: current.principal_id, name: current.username ?? current.principal_id },
      expiresAt: Date.parse(current.expires_at),
      tenants: [current, ...sessions.filter((view) => view !== current)].map((view) => ({
        key: view.tenant,
        name: view.tenant_name
      }))
    };
  }
}

export const browserSessions = new BrowserSessions();
