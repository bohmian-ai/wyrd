/**
 * Browser session lifecycle, same-origin transport, tenant validation,
 * tab-local Recent state, and credential-free cross-tab change notifications.
 */
import type { QueryClient } from '@tanstack/react-query';
import { classifyHttpError, fallbackProblem, isAbortError, parseProblem, SpaHttpError } from './problems';
import { createSessionQueryClient } from './query';

export const TENANT_KEY_PATTERN = /^[a-z0-9][a-z0-9_-]{0,62}$/;
const CHANNEL_NAME = 'wyrd-session-events';
const STORAGE_EVENT_KEY = 'wyrd-session-event';

export type SocialProvider = 'google' | 'github';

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
  signup_challenge_site_key?: string;
};

export type BrowserSessionView = {
  tenant: string;
  tenant_id: string;
  tenant_name: string;
  principal_id: string;
  username: string | null;
  permissions: string[];
  expires_at: string;
};

export type ProfileView = {
  tenant: string;
  principal_id: string;
  username: string | null;
  display_name: string | null;
  email: string | null;
  authentication: 'password' | 'sso' | 'google' | 'github';
  permissions: string[];
};

export type CredentialSummary = {
  id: string;
  prefix: string;
  name: string | null;
  permission_ceiling: string[] | null;
  created_at: string;
  expires_at: string | null;
  last_used_at: string | null;
  revoked_at: string | null;
};

export type CredentialListResponse = {
  credentials: CredentialSummary[];
  next_cursor: string | null;
};

export type RecentEntry = {
  readonly key: string;
  readonly href: string;
  readonly label: string;
};

export type SessionBroadcastEvent = {
  readonly tenant: string;
  readonly event: 'login' | 'logout' | 'switch' | 'password-changed' | 'expired';
  readonly nonce: string;
};

export function isValidTenantKey(tenantKey: string): boolean {
  return TENANT_KEY_PATTERN.test(tenantKey);
}

/** Extract a valid tenant key from a raw slug or a pasted same-origin/external workspace URL. */
export function tenantKeyOf(input: string): string | null {
  const raw = (/\/t\/([^/?#]+)/.exec(input)?.[1] ?? input).trim();
  return isValidTenantKey(raw) ? raw : null;
}

/**
 * Validate a `?next=` return target: must remain on the current origin and
 * under `/t/{tenantKey}/`. Rejects off-site URLs, protocol-relative URLs, and
 * other tenants.
 */
export function safeNextPath(raw: string | null | undefined, tenantKey: string, origin: string): string | null {
  if (!raw) return null;
  try {
    const base = new URL(origin);
    const target = new URL(raw, base);
    const prefix = `/t/${encodeURIComponent(tenantKey)}`;
    if (target.origin !== base.origin) return null;
    if (target.pathname !== prefix && !target.pathname.startsWith(`${prefix}/`)) return null;
    return target.pathname + target.search + target.hash;
  } catch {
    return null;
  }
}

/**
 * Perform a same-origin JSON request, forwarding TanStack Query's `AbortSignal`
 * and always keeping cookies on the same origin. Throws `SpaHttpError` for
 * non-2xx responses and network failures.
 */
export async function sameOriginJson<T>(
  path: string,
  options: { method?: 'GET' | 'POST' | 'PUT' | 'DELETE'; body?: unknown; signal?: AbortSignal } = {},
): Promise<T> {
  const { method = 'GET', body, signal } = options;
  let response: Response;
  try {
    response = await fetch(path, {
      method,
      credentials: 'same-origin',
      headers: body === undefined ? { accept: 'application/json' } : { accept: 'application/json', 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal,
    });
  } catch (cause) {
    if (isAbortError(cause)) {
      throw new SpaHttpError(0, fallbackProblem(0), 'aborted');
    }
    throw new SpaHttpError(503, fallbackProblem(503), 'unavailable');
  }

  if (response.status === 204) {
    return undefined as T;
  }

  const parsed = await response.json().catch(() => null);
  if (!response.ok) {
    const problem = parseProblem(response.status, parsed);
    throw new SpaHttpError(response.status, problem, classifyHttpError(response.status, problem));
  }
  return parsed as T;
}

/** Parse and validate a cross-tab session event payload; never carries secrets or credentials. */
export function parseSessionBroadcast(raw: unknown): SessionBroadcastEvent | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const obj = raw as Record<string, unknown>;
  if (typeof obj.tenant !== 'string' || !isValidTenantKey(obj.tenant)) return null;
  if (typeof obj.nonce !== 'string' || !obj.nonce) return null;
  if (
    obj.event !== 'login' &&
    obj.event !== 'logout' &&
    obj.event !== 'switch' &&
    obj.event !== 'password-changed' &&
    obj.event !== 'expired'
  ) {
    return null;
  }
  return { tenant: obj.tenant, event: obj.event, nonce: obj.nonce };
}

type Listener = () => void;

/**
 * Owns the active session's `QueryClient`, visibility gate, tab-local `Recent`
 * list (never persisted to storage), and credential-free cross-tab events.
 */
export class SessionController {
  #queryClient: QueryClient = createSessionQueryClient();
  #activeTenant: string | null = null;
  #activeViewer: string | null = null;
  #hidden = false;
  #recent: RecentEntry[] = [];
  #listeners = new Set<Listener>();
  #channel: BroadcastChannel | null = null;
  #lastNonce: string | null = null;
  #version = 0;
  #cleanupFns: Array<() => void> = [];

  constructor() {
    if (typeof window !== 'undefined') {
      if (typeof BroadcastChannel !== 'undefined') {
        try {
          const channel = new BroadcastChannel(CHANNEL_NAME);
          const onMessage = (event: MessageEvent<unknown>) => this.#handleIncoming(event.data);
          channel.addEventListener('message', onMessage);
          this.#channel = channel;
          this.#cleanupFns.push(() => {
            channel.removeEventListener('message', onMessage);
            channel.close();
          });
        } catch {
          this.#channel = null;
        }
      }
      const onStorage = (event: StorageEvent) => {
        if (event.key !== STORAGE_EVENT_KEY || !event.newValue) return;
        try {
          this.#handleIncoming(JSON.parse(event.newValue) as unknown);
        } catch {
          // Ignore malformed external storage noise.
        }
      };
      window.addEventListener('storage', onStorage);
      this.#cleanupFns.push(() => window.removeEventListener('storage', onStorage));
    }
  }

  get queryClient(): QueryClient {
    return this.#queryClient;
  }

  get hidden(): boolean {
    return this.#hidden;
  }

  get version(): number {
    return this.#version;
  }

  get activeTenant(): string | null {
    return this.#activeTenant;
  }

  get activeViewer(): string | null {
    return this.#activeViewer;
  }

  get recent(): readonly RecentEntry[] {
    return this.#recent;
  }

  subscribe(listener: Listener): () => void {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  }

  #emit(): void {
    for (const listener of this.#listeners) listener();
  }

  #handleIncoming(raw: unknown): void {
    const message = parseSessionBroadcast(raw);
    if (!message || message.nonce === this.#lastNonce) return;
    if (!this.#activeTenant || message.tenant !== this.#activeTenant) return;
    this.resetForIdentityChange({ broadcast: false });
  }

  /** Record the currently authenticated tenant/viewer; resets if either changed. */
  bindIdentity(tenant: string, viewer: string): void {
    if (this.#activeTenant && this.#activeViewer && (this.#activeTenant !== tenant || this.#activeViewer !== viewer)) {
      this.resetForIdentityChange({ broadcast: false });
    }
    this.#activeTenant = tenant;
    this.#activeViewer = viewer;
    this.#hidden = false;
    this.#emit();
  }

  /** Hide protected content (e.g. during BFCache restore) until session reconciles. */
  hideUntilReconciled(): void {
    if (this.#hidden) return;
    this.#hidden = true;
    this.#emit();
  }

  revealAfterReconcile(): void {
    if (!this.#hidden) return;
    this.#hidden = false;
    this.#emit();
  }

  /**
   * Clear tab-local Recent, hide protected UI, cancel pending reads, clear and
   * discard the old QueryClient, allocate a fresh one, and optionally notify
   * other tabs for the same tenant without any credentials.
   */
  resetForIdentityChange(options: { tenant?: string; event?: SessionBroadcastEvent['event']; broadcast?: boolean } = {}): QueryClient {
    const tenant = options.tenant ?? this.#activeTenant ?? undefined;
    const oldClient = this.#queryClient;
    this.#hidden = true;
    this.#recent = [];
    this.#activeTenant = null;
    this.#activeViewer = null;
    this.#version += 1;
    void oldClient.cancelQueries();
    oldClient.clear();
    this.#queryClient = createSessionQueryClient();
    if (options.broadcast !== false && tenant) {
      this.broadcast(tenant, options.event ?? 'logout');
    }
    this.#emit();
    return this.#queryClient;
  }

  /** Evict only a single refused resource query without signing out. */
  evictQuery(queryKey: readonly unknown[]): void {
    void this.#queryClient.cancelQueries({ queryKey });
    this.#queryClient.removeQueries({ queryKey });
  }

  /** Broadcast a credential-free session change event to sibling tabs. */
  broadcast(tenant: string, event: SessionBroadcastEvent['event']): void {
    if (!isValidTenantKey(tenant)) return;
    const nonce = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function' ? crypto.randomUUID() : `${Date.now()}-${Math.random()}`;
    this.#lastNonce = nonce;
    const payload: SessionBroadcastEvent = { tenant, event, nonce };
    this.#channel?.postMessage(payload);
    if (typeof localStorage !== 'undefined') {
      try {
        localStorage.setItem(STORAGE_EVENT_KEY, JSON.stringify(payload));
        localStorage.removeItem(STORAGE_EVENT_KEY);
      } catch {
        // Storage may be unavailable; BroadcastChannel already delivered.
      }
    }
  }

  /** Push a tab-local recent record (capped at 5 distinct entries, never persisted). */
  recordRecent(entry: RecentEntry): void {
    const next = [entry, ...this.#recent.filter((item) => item.key !== entry.key)].slice(0, 5);
    this.#recent = next;
    this.#emit();
  }

  dispose(): void {
    for (const fn of this.#cleanupFns) fn();
    this.#cleanupFns = [];
    void this.#queryClient.cancelQueries();
    this.#queryClient.clear();
  }
}
