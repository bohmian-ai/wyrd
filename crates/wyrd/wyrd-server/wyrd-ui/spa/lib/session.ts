/**
 * Browser session lifecycle, tab-local Recent state, and credential-free
 * cross-tab change notifications. Same-origin transport lives in `@spa/lib/http`.
 */
import type { QueryClient } from '@tanstack/react-query';
import type {
  BrowserSessionView,
  BrowserSessionsResponse,
  CredentialListResponse,
  CredentialMetadata,
  CurrentUserProfile,
  IssuedCredential,
  LoginMethodsResponse,
  SocialProvider,
} from '@spa/generated/contracts';
import { postBrowserLogout } from './http';
import { SpaHttpError, shownProblem, type ShownProblem } from './problems';
import { createSessionQueryClient } from './query';
import { TENANT_KEY_PATTERN, isValidTenantKey, tenantKeyOf } from './tenant';
import { safeNextPath } from './tenant-navigation';

export {
  TENANT_KEY_PATTERN,
  isValidTenantKey,
  safeNextPath,
  tenantKeyOf,
  type BrowserSessionView,
  type BrowserSessionsResponse,
  type CredentialListResponse,
  type CredentialMetadata,
  type CurrentUserProfile,
  type IssuedCredential,
  type LoginMethodsResponse,
  type SocialProvider,
};

const CHANNEL_NAME = 'wyrd-session-events';
const STORAGE_EVENT_KEY = 'wyrd-session-event';
const PENDING_PROVIDER_LOGIN_KEY = 'wyrd-pending-provider-login';

const PENDING_PROVIDER_LOGIN_MAX_AGE_MS = 10 * 60 * 1000;

type PendingProviderLogin = {
  readonly tenant: string;
  readonly startedAt: number;
  /** Where in the workspace to go once signed in; validated again when used. */
  readonly next?: string | null;
};

/**
 * Record a tiny non-secret marker before leaving for a provider redirect so
 * `TenantLayout` notifies sibling tabs once the confirmed fixed-return flow
 * completes, and can continue to `next`: the provider callback always returns
 * to tenant Home. Abandoned/failed attempts clear the marker on login/invitation mount.
 */
export function markPendingProviderLogin(tenant: string, next: string | null = null, now = Date.now()): void {
  if (!isValidTenantKey(tenant) || typeof sessionStorage === 'undefined') return;
  try {
    const payload: PendingProviderLogin = { tenant, startedAt: now, next };
    sessionStorage.setItem(PENDING_PROVIDER_LOGIN_KEY, JSON.stringify(payload));
  } catch {
    // Storage may be unavailable; login flow still succeeds.
  }
}

/** Clear any pending provider-login marker (called on login/invitation mount after failure or abandonment). */
export function clearPendingProviderLogin(tenant?: string): void {
  if (typeof sessionStorage === 'undefined') return;
  try {
    if (!tenant) {
      sessionStorage.removeItem(PENDING_PROVIDER_LOGIN_KEY);
      return;
    }
    const raw = sessionStorage.getItem(PENDING_PROVIDER_LOGIN_KEY);
    if (!raw) return;
    const parsed = JSON.parse(raw) as Partial<PendingProviderLogin>;
    if (!parsed.tenant || parsed.tenant === tenant) {
      sessionStorage.removeItem(PENDING_PROVIDER_LOGIN_KEY);
    }
  } catch {
    try {
      sessionStorage.removeItem(PENDING_PROVIDER_LOGIN_KEY);
    } catch {
      // Ignore cleanup failure.
    }
  }
}

/**
 * Consume the non-secret provider-login marker ONLY when landing on the
 * confirmed fixed-return tenant Home route (`/t/{tenant}`) within the valid
 * window. Prevents ordinary Home visits or failed/abandoned attempts from
 * broadcasting false login events. Returns where that login asked to continue,
 * or `null` when none completed here.
 */
export function consumePendingProviderLogin(
  tenant: string,
  options: { isFixedReturn: boolean; now?: number },
): { readonly next: string | null } | null {
  if (!options.isFixedReturn || typeof sessionStorage === 'undefined') return null;
  try {
    const raw = sessionStorage.getItem(PENDING_PROVIDER_LOGIN_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<PendingProviderLogin>;
    if (parsed.tenant !== tenant) return null;
    sessionStorage.removeItem(PENDING_PROVIDER_LOGIN_KEY);
    const now = options.now ?? Date.now();
    const age = typeof parsed.startedAt === 'number' ? now - parsed.startedAt : -1;
    if (age < 0 || age > PENDING_PROVIDER_LOGIN_MAX_AGE_MS) return null;
    return { next: typeof parsed.next === 'string' ? parsed.next : null };
  } catch {
    try {
      sessionStorage.removeItem(PENDING_PROVIDER_LOGIN_KEY);
    } catch {
      // Ignore cleanup failure.
    }
    return null;
  }
}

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
  #queryClient: QueryClient;
  #activeTenant: string | null = null;
  #activeViewer: string | null = null;
  #hidden = false;
  #redirecting = false;
  #recent: RecentEntry[] = [];
  #listeners = new Set<Listener>();
  #unauthenticatedListeners = new Set<Listener>();
  #channel: BroadcastChannel | null = null;
  #lastNonce: string | null = null;
  #version = 0;
  #cleanupFns: Array<() => void> = [];

  #makeQueryClient(): QueryClient {
    let created: QueryClient | null = null;
    created = createSessionQueryClient({
      onUnauthenticated: () => {
        // Only the active session's current QueryClient may trigger session expiry teardown.
        if (created !== this.#queryClient || !this.#activeTenant || this.#redirecting) return;
        for (const listener of this.#unauthenticatedListeners) listener();
      },
    });
    return created;
  }

  constructor() {
    this.#queryClient = this.#makeQueryClient();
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

  get redirecting(): boolean {
    return this.#redirecting;
  }

  /** Mark this tab as navigating away to sign-in so remounts do not re-reconcile. */
  markRedirecting(): void {
    this.#redirecting = true;
    this.#hidden = true;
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

  /** Subscribe to confirmed `401` expiry on any protected query belonging to the active client. */
  onUnauthenticated(listener: Listener): () => void {
    this.#unauthenticatedListeners.add(listener);
    return () => {
      this.#unauthenticatedListeners.delete(listener);
    };
  }

  #emit(): void {
    for (const listener of this.#listeners) listener();
  }

  #handleIncoming(raw: unknown): void {
    const message = parseSessionBroadcast(raw);
    if (!message || message.nonce === this.#lastNonce) return;
    this.#lastNonce = message.nonce;
    if (!this.#activeTenant || message.tenant !== this.#activeTenant) return;
    this.resetForIdentityChange({ broadcast: false });
  }

  /** Record the currently authenticated tenant/viewer; resets if either changed. */
  bindIdentity(tenant: string, viewer: string): void {
    if (
      this.#activeTenant &&
      this.#activeViewer &&
      (this.#activeTenant !== tenant || this.#activeViewer !== viewer)
    ) {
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
  resetForIdentityChange(
    options: { tenant?: string; event?: SessionBroadcastEvent['event']; broadcast?: boolean } = {},
  ): QueryClient {
    const tenant = options.tenant ?? this.#activeTenant ?? undefined;
    const oldClient = this.#queryClient;
    this.#hidden = true;
    this.#recent = [];
    this.#activeTenant = null;
    this.#activeViewer = null;
    this.#version += 1;
    void oldClient.cancelQueries();
    oldClient.clear();
    this.#queryClient = this.#makeQueryClient();
    if (options.broadcast !== false && tenant) {
      this.broadcast(tenant, options.event ?? 'logout');
    }
    this.#emit();
    return this.#queryClient;
  }

  /** Evict exactly one resource query, never its siblings, without signing out. */
  evictQuery(queryKey: readonly unknown[]): void {
    void this.#queryClient.cancelQueries({ queryKey, exact: true });
    this.#queryClient.removeQueries({ queryKey, exact: true });
  }

  /** Broadcast a credential-free session change event to sibling tabs. */
  broadcast(tenant: string, event: SessionBroadcastEvent['event']): void {
    if (!isValidTenantKey(tenant)) return;
    const nonce =
      typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
        ? crypto.randomUUID()
        : `${Date.now()}-${Math.random()}`;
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

  /**
   * Single authoritative logout action shared by both `WorkspaceShell` and
   * `AccountPage`. Treats `204` and already-expired `401` as signed out;
   * preserves valid sessions and returns the real problem on other failures.
   */
  async logout(tenantKey: string): Promise<{ ok: true } | { ok: false; problem: ShownProblem }> {
    try {
      await postBrowserLogout({ tenant: tenantKey });
    } catch (cause) {
      if (!(cause instanceof SpaHttpError && cause.kind === 'unauthenticated')) {
        return { ok: false, problem: shownProblem(cause) };
      }
    }
    this.resetForIdentityChange({ tenant: tenantKey, event: 'logout', broadcast: true });
    return { ok: true };
  }

  /** Push a tab-local recent record (capped at 5 distinct entries, never persisted). */
  recordRecent(entry: RecentEntry): void {
    const next = [entry, ...this.#recent.filter((item) => item.key !== entry.key)].slice(0, 5);
    this.#recent = next;
    this.#emit();
  }

  /** Drop the Recent entry of a record the reader can no longer read. */
  forgetRecent(key: string): void {
    const next = this.#recent.filter((entry) => entry.key !== key);
    if (next.length === this.#recent.length) return;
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
