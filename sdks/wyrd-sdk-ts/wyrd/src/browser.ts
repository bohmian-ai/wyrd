/**
 * Browser real-user monitoring: the browser-safe `wyrd-ai/browser` entry.
 *
 * {@link initBrowserRum} collects the configured signals of one page —
 * navigation and SPA views, `fetch`/XHR resources, JavaScript errors and
 * unhandled rejections, explicit named actions, long tasks, and the LCP, INP
 * and CLS Core Web Vitals — and posts bounded JSON batches to the
 * application's own same-origin relay. The relay holds the application's
 * Wyrd service credential and forwards each batch unchanged to Wyrd, which
 * decides tenant, application and Service attribution; this module never
 * holds a Wyrd credential and imports no native addon, Node API, or Wyrd
 * client.
 *
 * Collection never waits on delivery: instrumented `fetch`/XHR calls return
 * the application's own promise, and batches are sent from timers with
 * bounded queue, batch, and retry limits whose losses are counted in
 * {@link BrowserRum.diagnostics}. Every event and batch keeps its identity
 * across retries, so Wyrd stores a retried event once.
 *
 * Nothing is scraped automatically: no DOM text, form values, request or
 * response bodies, headers, cookies, or full query strings. Views and
 * resources are named by the configured normalizers, actions only by
 * {@link BrowserRum.addAction}, and a user identity only by
 * {@link BrowserRum.setUser}.
 */

import { type Metric, onCLS, onINP, onLCP } from "web-vitals";
import type { RumBatch, RumError, RumEvent, RumResource, RumView, RumVital } from "./card-types.js";

/** A browser signal the SDK can collect. */
export type RumSignal = "view" | "resource" | "error" | "action" | "long_task" | "vital";

/** Every signal, the default of {@link BrowserRumOptions.signals}. */
export const RUM_SIGNALS: ReadonlyArray<RumSignal> = ["view", "resource", "error", "action", "long_task", "vital"];

/** The SDK name every batch reports. */
export const RUM_SDK_NAME = "wyrd-ai/browser";

/** The SDK version every batch reports. */
export const RUM_SDK_VERSION = "0.4.2";

export type {
  RumAction,
  RumBatch,
  RumError,
  RumEvent,
  RumLongTask,
  RumResource,
  RumView,
  RumVital,
} from "./card-types.js";

/** Fields every event carries, whatever its kind. */
type RumEventBase = "event_id" | "session_id" | "view_id" | "sequence" | "client_time" | "user_id";

/** An origin, and optionally a path prefix, whose requests receive W3C trace context. */
export type RumTraceTarget = string | RegExp | { readonly origin: string; readonly pathPrefix?: string };

/** Bounds on queueing and delivery. Every field is optional and documented with its default. */
export type RumBatchOptions = {
  /** Most events in one batch. Default 100. */
  readonly maxEvents?: number;
  /** Most JSON bytes in one batch; a larger single event is dropped. Default 65 536. */
  readonly maxBytes?: number;
  /** Longest an event waits before its batch is sent, in milliseconds. Default 5 000. */
  readonly flushIntervalMs?: number;
  /** Most events queued while a batch is in flight; newer events are dropped. Default 1 000. */
  readonly maxQueueEvents?: number;
  /** Retries of one batch after a retryable failure before it is dropped. Default 5. */
  readonly maxRetries?: number;
  /** First retry delay in milliseconds, doubled per retry up to 60 000. Default 1 000. */
  readonly retryDelayMs?: number;
};

/** Session policy. */
export type RumSessionOptions = {
  /** Inactivity after which a new session starts, in milliseconds. Default 1 800 000 (30 minutes). */
  readonly idleTimeoutMs?: number;
  /** Longest one session lasts, in milliseconds. Default 14 400 000 (four hours). */
  readonly maxDurationMs?: number;
  /** `session_storage` keeps the session across reloads of one tab; `memory` keeps it per page. Default `session_storage`. */
  readonly storage?: "session_storage" | "memory";
};

/** Configuration of {@link initBrowserRum}. */
export type BrowserRumOptions = {
  /** The application's same-origin relay URL, such as `/rum`. A cross-origin URL throws. */
  readonly endpoint: string;
  /** The deployed release, matched by Wyrd against the application's Service versions. */
  readonly release: string;
  /** The deployment environment, matched by Wyrd against the application's environments. */
  readonly environment: string;
  /** `started` (the default) begins collecting at once; `stopped` waits for {@link BrowserRum.start}. */
  readonly initialState?: "started" | "stopped";
  /** The signals to collect. Default every {@link RumSignal}. */
  readonly signals?: ReadonlyArray<RumSignal>;
  /** Fraction of sessions collected, 0 to 1. Default 1. Sampled data is not total traffic. */
  readonly sessionSampleRate?: number;
  /** Session policy. */
  readonly session?: RumSessionOptions;
  /** Names a view from the page URL. Default: the path, without query string or fragment. */
  readonly normalizeRoute?: (url: URL) => string;
  /** Names a resource from its URL, or `null` to skip it. Default: origin and path, without query or fragment. */
  readonly normalizeResource?: (url: URL) => string | null;
  /** Filters or redacts each event before it is queued; `null` drops it. */
  readonly beforeSend?: (event: RumEvent) => RumEvent | null;
  /** Origins and paths whose requests receive a W3C `traceparent`. Default none. */
  readonly traceTargets?: ReadonlyArray<RumTraceTarget>;
  /** Queueing and delivery bounds. */
  readonly batch?: RumBatchOptions;
};

/** Why an event or batch was not delivered. */
export type RumDropReason =
  | "queue_full"
  | "oversize"
  | "filtered"
  | "filter_failed"
  | "rejected"
  | "retries_exhausted"
  | "cleared";

/** Collection and delivery diagnostics. */
export type RumDiagnostics = {
  /** Whether collection is running. */
  readonly state: "started" | "stopped";
  /** Whether the current session is sampled in; `null` before any session. */
  readonly sampled: boolean | null;
  /** Events waiting for a batch. */
  readonly queued: number;
  /** Events in the batch being delivered or retried. */
  readonly in_flight: number;
  /** Events delivered and accepted by the relay. */
  readonly delivered: number;
  /** Delivery attempts that failed and were retried. */
  readonly failed_attempts: number;
  /** Events dropped, by reason. */
  readonly dropped: Readonly<Record<RumDropReason, number>>;
  /** The last delivery failure, such as `status 503` or `network`. */
  readonly last_failure: string | null;
};

/** A running browser collector. */
export type BrowserRum = {
  /** Start or resume collection and delivery. */
  readonly start: () => void;
  /** Stop collection and delivery; queued events stay until {@link BrowserRum.clear} or the next start. */
  readonly stop: () => void;
  /** Drop every queued and retrying event. */
  readonly clear: () => void;
  /** Send queued events now; resolves when the attempt settles. */
  readonly flush: () => Promise<void>;
  /** Record one explicit named action. */
  readonly addAction: (name: string, options?: { readonly durationMs?: number }) => void;
  /** Record one handled error. */
  readonly addError: (error: unknown) => void;
  /** Attach a deliberately chosen user identity to later events, or `null` to remove it. */
  readonly setUser: (id: string | null) => void;
  /** Collection and delivery diagnostics. */
  readonly diagnostics: () => RumDiagnostics;
};

/** Longest accepted error message. */
const MAX_MESSAGE = 2048;
/** Longest accepted raw stack. */
const MAX_STACK = 16 * 1024;
/** Longest accepted name: view, resource, action, user. */
const MAX_NAME = 512;
/** Longest retry delay. */
const MAX_RETRY_DELAY_MS = 60_000;
/** Most bytes `fetch` keepalive may carry while the page unloads. */
const KEEPALIVE_BYTES = 60_000;
/** Session storage key. */
const SESSION_KEY = "wyrd.rum.session";

/** A random lowercase hex string of `bytes` bytes. */
function hex(bytes: number): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (byte) => byte.toString(16).padStart(2, "0")).join(
    "",
  );
}

/** A new UUIDv7: 48 bits of Unix milliseconds, then random bits. */
export function uuidv7(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  let millis = Date.now();
  for (let index = 5; index >= 0; index--) {
    bytes[index] = millis % 256;
    millis = Math.floor(millis / 256);
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const text = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${text.slice(0, 8)}-${text.slice(8, 12)}-${text.slice(12, 16)}-${text.slice(16, 20)}-${text.slice(20)}`;
}

/** `value` cut to `limit` UTF-16 units. */
function truncate(value: string, limit: number): string {
  return value.length > limit ? value.slice(0, limit) : value;
}

/** The default view name: the path alone. */
function defaultRoute(url: URL): string {
  return url.pathname;
}

/** The default resource name: origin and path, no query or fragment. */
function defaultResource(url: URL): string {
  return `${url.origin}${url.pathname}`;
}

/** Whether `url` matches one of `targets`. */
function traced(url: URL, targets: ReadonlyArray<RumTraceTarget>): boolean {
  return targets.some((target) => {
    if (typeof target === "string") {
      return url.origin === target;
    }
    if (target instanceof RegExp) {
      return target.test(url.href);
    }
    return url.origin === target.origin && url.pathname.startsWith(target.pathPrefix ?? "/");
  });
}

/** Whether the browser's `PerformanceObserver` reports `type`. */
function observes(type: string): boolean {
  return typeof PerformanceObserver !== "undefined" && PerformanceObserver.supportedEntryTypes?.includes(type) === true;
}

/** One stored session. */
type Session = { id: string; startedAt: number; lastActivity: number; sampled: boolean; sequence: number };

/** One batch being delivered. */
type InFlight = { readonly batch: RumBatch; readonly body: string; attempts: number };

/** Most stack files one error names a debug id for, as the server bounds it. */
const MAX_DEBUG_IDS = 64;

/** A stack frame's file URL, before its `:line:column`. */
const FRAME_FILE = /((?:https?|file):\/\/[^\s()@]+?):\d+:\d+/g;

/**
 * File URL → build debug id, read from the `globalThis.__wyrdDebugIds`
 * registrations `wyrd rum sourcemaps inject` adds to each bundle: each key is
 * the stack of an error created in that bundle, whose first frame names it.
 */
const debugIdFiles = new Map<string, string>();

/** The registrations already read into {@link debugIdFiles}. */
let debugIdsRead = 0;

/** The build debug id of each injected bundle `stack` runs in, when any registered one. */
function debugIdsOf(stack: string): Record<string, string> | undefined {
  const registry = (globalThis as { __wyrdDebugIds?: Record<string, string> }).__wyrdDebugIds;
  if (registry !== null && typeof registry === "object") {
    const registrations = Object.entries(registry);
    for (const [registration, id] of registrations.slice(debugIdsRead)) {
      const file = [...registration.matchAll(FRAME_FILE)][0]?.[1];
      if (file !== undefined && typeof id === "string") {
        debugIdFiles.set(file, id);
      }
    }
    debugIdsRead = registrations.length;
  }
  const found: Record<string, string> = {};
  let count = 0;
  for (const [, file] of stack.matchAll(FRAME_FILE)) {
    const id = file === undefined ? undefined : debugIdFiles.get(file);
    if (file !== undefined && id !== undefined && !(file in found) && count < MAX_DEBUG_IDS) {
      found[file] = id;
      count += 1;
    }
  }
  return count === 0 ? undefined : found;
}

/** The error `value` names: its type, message, stack and the stack's build debug ids. */
function describe(value: unknown, source: RumError["source"]): RumError {
  if (value instanceof Error) {
    const stack = typeof value.stack === "string" ? truncate(value.stack, MAX_STACK) : null;
    const debugIds = stack === null ? undefined : debugIdsOf(stack);
    return {
      source,
      type: truncate(value.name || "Error", MAX_NAME),
      message: truncate(value.message, MAX_MESSAGE),
      stack,
      ...(debugIds === undefined ? {} : { debug_ids: debugIds }),
    };
  }
  return { source, type: "Error", message: truncate(String(value), MAX_MESSAGE), stack: null };
}

/** Validates a non-negative finite option, or returns its default. */
function bound(value: number | undefined, fallback: number, name: string, max = Number.MAX_SAFE_INTEGER): number {
  if (value === undefined) {
    return fallback;
  }
  if (!Number.isFinite(value) || value < 0 || value > max) {
    throw new RangeError(`${name} must be a finite number between 0 and ${max}`);
  }
  return value;
}

/**
 * Start browser collection for this page and return its controls.
 *
 * Call it once, as early as the application allows. With `initialState:
 * "stopped"`, nothing is observed or sent until {@link BrowserRum.start}, so
 * an application can connect its own consent decision; Wyrd supplies no
 * consent policy.
 *
 * @param options - Endpoint, release, environment and collection policy.
 * @returns The collector's controls.
 * @throws {TypeError} When `endpoint` is not same-origin or `release`/`environment` is empty.
 * @throws {RangeError} When a numeric option is out of range.
 */
export function initBrowserRum(options: BrowserRumOptions): BrowserRum {
  const endpoint = new URL(options.endpoint, location.href);
  if (endpoint.origin !== location.origin) {
    throw new TypeError("endpoint must be the application's same-origin relay");
  }
  if (options.release.length === 0 || options.environment.length === 0) {
    throw new TypeError("release and environment must be non-empty");
  }
  const sampleRate = bound(options.sessionSampleRate, 1, "sessionSampleRate", 1);
  const maxEvents = Math.max(1, bound(options.batch?.maxEvents, 100, "batch.maxEvents"));
  const maxBytes = Math.max(1024, bound(options.batch?.maxBytes, 64 * 1024, "batch.maxBytes"));
  const flushIntervalMs = bound(options.batch?.flushIntervalMs, 5_000, "batch.flushIntervalMs");
  const maxQueueEvents = Math.max(1, bound(options.batch?.maxQueueEvents, 1_000, "batch.maxQueueEvents"));
  const maxRetries = bound(options.batch?.maxRetries, 5, "batch.maxRetries");
  const retryDelayMs = bound(options.batch?.retryDelayMs, 1_000, "batch.retryDelayMs");
  const idleTimeoutMs = bound(options.session?.idleTimeoutMs, 30 * 60_000, "session.idleTimeoutMs");
  const maxDurationMs = bound(options.session?.maxDurationMs, 4 * 60 * 60_000, "session.maxDurationMs");
  const storage = options.session?.storage ?? "session_storage";
  const signals = new Set(options.signals ?? RUM_SIGNALS);
  const normalizeRoute = options.normalizeRoute ?? defaultRoute;
  const normalizeResource = options.normalizeResource ?? defaultResource;
  const traceTargets = options.traceTargets ?? [];
  const support = { lcp: observes("largest-contentful-paint"), inp: observes("event"), cls: observes("layout-shift") };
  const originalFetch = globalThis.fetch?.bind(globalThis);

  let state: "started" | "stopped" = "stopped";
  let session: Session | null = null;
  let viewId: string | null = null;
  let initialViewId: string | null = null;
  let userId: string | null = null;
  let queue: { event: RumEvent; bytes: number }[] = [];
  let inFlight: InFlight | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  /** When the armed `timer` fires, in epoch milliseconds; a sooner delivery re-arms it. */
  let timerDue = 0;
  let sending: Promise<void> | null = null;
  let installed = false;
  let delivered = 0;
  let failedAttempts = 0;
  let lastFailure: string | null = null;
  const dropped: Record<RumDropReason, number> = {
    queue_full: 0,
    oversize: 0,
    filtered: 0,
    filter_failed: 0,
    rejected: 0,
    retries_exhausted: 0,
    cleared: 0,
  };

  /** The stored session, if it is still current. */
  function storedSession(now: number): Session | null {
    let stored = session;
    if (stored === null && storage === "session_storage") {
      try {
        const text = globalThis.sessionStorage?.getItem(SESSION_KEY);
        stored = text ? (JSON.parse(text) as Session) : null;
      } catch {
        stored = null;
      }
    }
    if (stored === null || now - stored.lastActivity > idleTimeoutMs || now - stored.startedAt > maxDurationMs) {
      return null;
    }
    return stored;
  }

  /** The current session, renewed when expired, with its activity recorded. */
  function currentSession(): Session {
    const now = Date.now();
    const current = storedSession(now) ?? {
      id: uuidv7(),
      startedAt: now,
      lastActivity: now,
      sampled: Math.random() < sampleRate,
      sequence: 0,
    };
    current.lastActivity = now;
    session = current;
    if (storage === "session_storage") {
      try {
        globalThis.sessionStorage?.setItem(SESSION_KEY, JSON.stringify(current));
      } catch {
        // Storage may be unavailable or full; the in-memory session continues.
      }
    }
    return current;
  }

  /** Queue one event of `kind`, when collection and its signal are on and the session is sampled. */
  function record(signal: RumSignal, body: DistributiveOmit<RumEvent, RumEventBase>): void {
    if (state !== "started" || !signals.has(signal)) {
      return;
    }
    const current = currentSession();
    if (!current.sampled) {
      return;
    }
    current.sequence += 1;
    let event = {
      event_id: uuidv7(),
      session_id: current.id,
      view_id: body.kind === "vital" ? (initialViewId ?? viewId) : viewId,
      sequence: current.sequence,
      client_time: new Date().toISOString(),
      user_id: userId,
      ...body,
    } as RumEvent;
    if (options.beforeSend !== undefined) {
      try {
        const kept = options.beforeSend(event);
        if (kept === null) {
          dropped.filtered += 1;
          return;
        }
        event = kept;
      } catch {
        dropped.filter_failed += 1;
        return;
      }
    }
    enqueue(event);
  }

  /** Add `event` to the queue, replacing an earlier queued sample of the same view and vital. */
  function enqueue(event: RumEvent): void {
    const bytes = JSON.stringify(event).length;
    if (bytes > maxBytes - 512) {
      dropped.oversize += 1;
      return;
    }
    if (event.kind === "vital") {
      const earlier = queue.findIndex(
        ({ event: queued }) =>
          queued.kind === "vital" && queued.view_id === event.view_id && queued.vital.name === event.vital.name,
      );
      if (earlier !== -1) {
        queue[earlier] = { event, bytes };
        return;
      }
    }
    if (queue.length >= maxQueueEvents) {
      dropped.queue_full += 1;
      return;
    }
    queue.push({ event, bytes });
    const queuedBytes = queue.reduce((total, entry) => total + entry.bytes, 0);
    schedule(queue.length >= maxEvents || queuedBytes >= maxBytes - 512 ? 0 : flushIntervalMs);
  }

  /** Arm the delivery timer to fire within `delay` milliseconds. */
  function schedule(delay: number): void {
    if (state !== "started") {
      return;
    }
    const due = Date.now() + delay;
    if (timer !== null) {
      if (due >= timerDue) {
        return;
      }
      clearTimeout(timer);
    }
    timerDue = due;
    timer = setTimeout(() => {
      timer = null;
      void deliver(false);
    }, delay);
  }

  /** Take the next batch from the queue. */
  function nextBatch(): InFlight | null {
    if (queue.length === 0) {
      return null;
    }
    const events: RumEvent[] = [];
    let bytes = 256;
    while (queue.length > 0 && events.length < maxEvents && bytes + queue[0].bytes + 1 <= maxBytes) {
      const entry = queue.shift();
      if (entry === undefined) {
        break;
      }
      events.push(entry.event);
      bytes += entry.bytes + 1;
    }
    const batch: RumBatch = {
      batch_id: uuidv7(),
      release: options.release,
      environment: options.environment,
      sample_rate: sampleRate,
      sdk: { name: RUM_SDK_NAME, version: RUM_SDK_VERSION },
      events,
    };
    return { batch, body: JSON.stringify(batch), attempts: 0 };
  }

  /**
   * Send the in-flight batch, or the next one, once; reschedules retries and further batches.
   * Every delivery path (timer, flush, page hide) routes here, so a stopped collector sends nothing.
   */
  function deliver(unloading: boolean): Promise<void> {
    if (state !== "started") {
      return Promise.resolve();
    }
    if (sending !== null) {
      return sending;
    }
    sending = (async () => {
      inFlight ??= nextBatch();
      const current = inFlight;
      if (current === null || originalFetch === undefined) {
        return;
      }
      let retry: boolean;
      try {
        const response = await originalFetch(endpoint.href, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: current.body,
          credentials: "same-origin",
          keepalive: unloading && current.body.length <= KEEPALIVE_BYTES,
        });
        if (response.ok) {
          delivered += current.batch.events.length;
          inFlight = null;
          return;
        }
        lastFailure = `status ${response.status}`;
        retry = response.status === 408 || response.status === 429 || response.status >= 500;
      } catch {
        lastFailure = "network";
        retry = true;
      }
      if (inFlight !== current) {
        return;
      }
      failedAttempts += 1;
      if (!retry) {
        dropped.rejected += current.batch.events.length;
        inFlight = null;
      } else if (current.attempts >= maxRetries) {
        dropped.retries_exhausted += current.batch.events.length;
        inFlight = null;
      } else {
        current.attempts += 1;
      }
    })().finally(() => {
      sending = null;
      if (inFlight !== null) {
        const delay = Math.min(retryDelayMs * 2 ** Math.max(0, inFlight.attempts - 1), MAX_RETRY_DELAY_MS);
        schedule(delay);
      } else if (queue.length > 0) {
        schedule(0);
      }
    });
    return sending;
  }

  /** Begin a view named from the current location. */
  function beginView(loadingType: RumView["loading_type"]): void {
    if (state !== "started") {
      return;
    }
    const next = uuidv7();
    viewId = next;
    if (loadingType === "initial") {
      initialViewId = next;
    }
    record("view", {
      kind: "view",
      view: {
        name: truncate(normalizeRoute(new URL(location.href)), MAX_NAME),
        loading_type: loadingType,
        vital_support: support,
      },
    });
  }

  /** The `traceparent` to send to `url`, when it is an allowed trace target and collection is on. */
  function traceFor(url: URL): { traceId: string; spanId: string; header: string } | null {
    if (state !== "started" || !signals.has("resource") || !traced(url, traceTargets)) {
      return null;
    }
    const current = currentSession();
    if (!current.sampled) {
      return null;
    }
    const traceId = hex(16);
    const spanId = hex(8);
    return { traceId, spanId, header: `00-${traceId}-${spanId}-01` };
  }

  /** Record one settled request. */
  function settle(
    initiator: RumResource["initiator"],
    method: string,
    url: URL,
    started: number,
    outcome: RumResource["outcome"],
    status: number | undefined,
    trace: { traceId: string; spanId: string } | null,
  ): void {
    let name: string | null;
    try {
      name = normalizeResource(url);
    } catch {
      name = null;
    }
    if (name === null) {
      return;
    }
    record("resource", {
      kind: "resource",
      resource: {
        initiator,
        method: method.toUpperCase(),
        url: truncate(name, MAX_NAME),
        duration_ms: Math.max(0, performance.now() - started),
        outcome,
        status_code: status ?? null,
        trace_id: trace?.traceId ?? null,
        span_id: trace?.spanId ?? null,
      },
    });
  }

  /** Whether `url` is the relay itself, which is never instrumented. */
  function isRelay(url: URL): boolean {
    return url.origin === endpoint.origin && url.pathname === endpoint.pathname;
  }

  /** Install the page hooks once; each checks `state` so a stopped collector records nothing. */
  function install(): void {
    if (installed) {
      return;
    }
    installed = true;
    if (originalFetch !== undefined) {
      globalThis.fetch = (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        let url: URL;
        try {
          url = new URL(input instanceof Request ? input.url : String(input), location.href);
        } catch {
          return originalFetch(input, init);
        }
        if (state !== "started" || !signals.has("resource") || isRelay(url)) {
          return originalFetch(input, init);
        }
        const method = init?.method ?? (input instanceof Request ? input.method : "GET");
        const trace = traceFor(url);
        let sent = init;
        if (trace !== null) {
          const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
          headers.set("traceparent", trace.header);
          sent = { ...init, headers };
        }
        const started = performance.now();
        const pending = originalFetch(input, sent);
        pending.then(
          (response) => settle("fetch", method, url, started, "ok", response.status, trace),
          (error: unknown) =>
            settle(
              "fetch",
              method,
              url,
              started,
              error instanceof DOMException && error.name === "AbortError" ? "aborted" : "error",
              undefined,
              trace,
            ),
        );
        return pending;
      };
    }
    if (typeof XMLHttpRequest !== "undefined") {
      const prototype = XMLHttpRequest.prototype;
      const open = prototype.open;
      const send = prototype.send;
      const abort = prototype.abort;
      const requests = new WeakMap<XMLHttpRequest, { method: string; url: URL }>();
      /** Settles a request's instrumentation when its object is reopened before its own `loadend` ran. */
      const listening = new WeakMap<XMLHttpRequest, () => void>();
      /** Marks a request aborted before the native `abort` dispatches, whatever handler runs first. */
      const aborting = new WeakMap<XMLHttpRequest, () => void>();
      prototype.abort = function (this: XMLHttpRequest) {
        aborting.get(this)?.();
        return abort.call(this);
      };
      prototype.open = function (this: XMLHttpRequest, method: string, url: string | URL, ...rest: unknown[]) {
        listening.get(this)?.();
        try {
          requests.set(this, { method, url: new URL(String(url), location.href) });
        } catch {
          requests.delete(this);
        }
        return (open as (...args: unknown[]) => void).call(this, method, url, ...rest);
      } as typeof prototype.open;
      prototype.send = function (this: XMLHttpRequest, body?: Document | XMLHttpRequestBodyInit | null) {
        const request = requests.get(this);
        if (request !== undefined && state === "started" && signals.has("resource") && !isRelay(request.url)) {
          const trace = traceFor(request.url);
          if (trace !== null) {
            this.setRequestHeader("traceparent", trace.header);
          }
          const started = performance.now();
          let aborted = false;
          const onAbort = () => {
            aborted = true;
          };
          const finish = () => {
            retire();
            const outcome = aborted ? "aborted" : this.status === 0 ? "error" : "ok";
            settle("xhr", request.method, request.url, started, outcome, this.status || undefined, trace);
          };
          // A request's own `loadend` always sees DONE; one that sees another state is the trailing
          // event of the request an application `load` or `abort` handler just reopened.
          const onLoadEnd = () => {
            if (this.readyState === XMLHttpRequest.DONE) {
              finish();
            }
          };
          const retire = () => {
            this.removeEventListener("abort", onAbort);
            this.removeEventListener("loadend", onLoadEnd);
            listening.delete(this);
            aborting.delete(this);
          };
          listening.get(this)?.();
          // A reopen inside a `loadend` handler runs before this listener, so it settles here; a
          // reopen mid-flight terminates the request without events, so it settles as aborted.
          aborting.set(this, onAbort);
          listening.set(this, () => {
            aborted ||= this.readyState !== XMLHttpRequest.DONE;
            finish();
          });
          this.addEventListener("abort", onAbort);
          this.addEventListener("loadend", onLoadEnd);
        }
        return send.call(this, body);
      };
    }
    for (const method of ["pushState", "replaceState"] as const) {
      const original = history[method];
      history[method] = function (this: History, ...args: Parameters<History["pushState"]>) {
        const before = location.href;
        original.apply(this, args);
        if (location.href !== before && normalizeRoute(new URL(before)) !== normalizeRoute(new URL(location.href))) {
          beginView("route_change");
        }
      };
    }
    addEventListener("popstate", () => beginView("route_change"));
    addEventListener("error", (event: ErrorEvent) => {
      if (event instanceof ErrorEvent && (event.error !== undefined || event.message)) {
        record("error", { kind: "error", error: describe(event.error ?? event.message, "error") });
      }
    });
    addEventListener("unhandledrejection", (event: PromiseRejectionEvent) => {
      record("error", { kind: "error", error: describe(event.reason, "unhandled_rejection") });
    });
    addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") {
        void deliver(true);
      }
    });
    addEventListener("pagehide", () => void deliver(true));
    if (observes("longtask")) {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          record("long_task", { kind: "long_task", long_task: { duration_ms: entry.duration } });
        }
      }).observe({ type: "longtask", buffered: true });
    }
    const vital = (unit: RumVital["unit"]) => (metric: Metric) => {
      if (metric.name === "LCP" || metric.name === "INP" || metric.name === "CLS") {
        record("vital", {
          kind: "vital",
          vital: { name: metric.name, value: metric.value, unit, metric_id: metric.id },
        });
      }
    };
    onLCP(vital("ms"), { reportAllChanges: true });
    onINP(vital("ms"), { reportAllChanges: true });
    onCLS(vital("unitless"), { reportAllChanges: true });
  }

  /** Start or resume collection. */
  function start(): void {
    if (state === "started") {
      return;
    }
    state = "started";
    install();
    if (queue.length > 0 || inFlight !== null) {
      schedule(0);
    }
    if (viewId === null) {
      beginView("initial");
    }
  }

  /** Stop collection and delivery. */
  function stop(): void {
    state = "stopped";
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  /** Drop every queued and retrying event. */
  function clear(): void {
    dropped.cleared += queue.length + (inFlight?.batch.events.length ?? 0);
    queue = [];
    inFlight = null;
  }

  if ((options.initialState ?? "started") === "started") {
    start();
  }

  return {
    start,
    stop,
    clear,
    flush: () => (state === "started" ? deliver(false) : Promise.resolve()),
    addAction: (name, actionOptions) => {
      if (name.length === 0) {
        throw new TypeError("action name must be non-empty");
      }
      const durationMs = actionOptions?.durationMs;
      record("action", {
        kind: "action",
        action: {
          name: truncate(name, MAX_NAME),
          duration_ms: durationMs === undefined ? null : bound(durationMs, 0, "durationMs"),
        },
      });
    },
    addError: (error) => record("error", { kind: "error", error: describe(error, "manual") }),
    setUser: (id) => {
      userId = id === null ? null : truncate(id, MAX_NAME);
    },
    diagnostics: () => ({
      state,
      sampled: session?.sampled ?? null,
      queued: queue.length,
      in_flight: inFlight?.batch.events.length ?? 0,
      delivered,
      failed_attempts: failedAttempts,
      dropped: { ...dropped },
      last_failure: lastFailure,
    }),
  };
}

/** `Omit` applied to each member of a union. */
type DistributiveOmit<T, K extends PropertyKey> = T extends unknown ? Omit<T, K> : never;
