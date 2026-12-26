/**
 * Reusable Chromium timing and request recorder for SPA budget verification.
 * Starts before preload, navigation, or input; tracks route-module imports and
 * selected-session lookups separately from product HTTP requests; records every
 * attempt, redirect, failure, cancellation, first-useful-render, last-request
 * completion, and quiet settlement. Redacts sensitive query parameter values.
 */
import type { Page, Request, Response } from 'playwright';

/** `external` is any HTTP request to another origin, such as an identity provider. */
export type RequestCategory = 'module' | 'asset' | 'session' | 'product' | 'other' | 'external';

export type RecordedRequest = {
  readonly id: number;
  readonly method: string;
  readonly path: string;
  readonly category: RequestCategory;
  readonly resourceType: string;
  readonly redirectedFrom: boolean;
  readonly startMs: number;
  endMs: number | null;
  status: number | null;
  failed: boolean;
  cancelled: boolean;
};

export type RecordedWave = {
  readonly startMs: number;
  readonly endMs: number;
  readonly requests: readonly RecordedRequest[];
};

export type BudgetExpectation = {
  readonly maxWaves?: number;
  readonly maxRequests?: number;
  readonly requiredPaths?: readonly string[];
  readonly forbiddenSubstrings?: readonly string[];
  /** Assert every listed path started before the earliest listed path finished (true parallel start). */
  readonly parallelPaths?: readonly string[];
};

export type RecorderSummary = {
  readonly firstUsefulRenderMs: number | null;
  readonly lastCompletedMs: number | null;
  readonly settledMs: number | null;
  readonly moduleCount: number;
  readonly assetCount: number;
  readonly sessionCount: number;
  readonly productCount: number;
  readonly redirectedCount: number;
  readonly httpErrorCount: number;
  readonly failedCount: number;
  readonly cancelledCount: number;
  readonly productWaves: readonly RecordedWave[];
};

const SENSITIVE_QUERY_PARAMS = new Set([
  'code',
  'proof',
  'token',
  'access_token',
  'id_token',
  'secret',
  'credential',
  'invitation',
  'reset_code',
  'state',
  'nonce',
  'password',
]);

/** Redact sensitive query parameter values while preserving safe routing/pagination keys. */
export function sanitizePath(rawPath: string): string {
  const queryIndex = rawPath.indexOf('?');
  if (queryIndex === -1) return rawPath;
  const pathname = rawPath.slice(0, queryIndex);
  const params = new URLSearchParams(rawPath.slice(queryIndex + 1));
  const safe = new URLSearchParams();
  for (const [key, value] of params.entries()) {
    safe.append(key, SENSITIVE_QUERY_PARAMS.has(key.toLowerCase()) ? '<redacted>' : value);
  }
  const encoded = safe.toString();
  return encoded ? `${pathname}?${encoded}` : pathname;
}

/** Classify an origin-relative request path into JS module, static asset, selected-session, product, or other. */
export function categorizeRequest(method: string, path: string, resourceType = ''): RequestCategory {
  const pathname = path.split('?')[0] ?? path;
  if (resourceType === 'script' || (pathname.startsWith('/assets/') && pathname.endsWith('.js'))) return 'module';
  if (pathname.startsWith('/assets/')) return 'asset';
  if (method === 'GET' && /^\/auth\/browser\/session\?tenant=/.test(path)) return 'session';
  if (path.startsWith('/auth/browser/') || path.startsWith('/v1/tenants/')) return 'product';
  return 'other';
}

/** Records HTTP requests against a Playwright `Page` for budget and wave assertions. */
export class SpaRequestRecorder {
  readonly #origin: string;
  #startedAt: number;
  #firstUsefulRenderMs: number | null = null;
  #lastCompletedMs: number | null = null;
  #settledMs: number | null = null;
  #lastActivityAt: number;
  readonly #requests: RecordedRequest[] = [];
  readonly #inFlight = new Set<Request>();
  readonly #byRequest = new Map<Request, RecordedRequest>();
  readonly #docSeqByRequest = new Map<Request, number>();
  readonly #onRequest: (request: Request) => void;
  readonly #onResponse: (response: Response) => void;
  readonly #onFinished: (request: Request) => void;
  readonly #onFailed: (request: Request) => void;
  readonly #onDocumentLoad: () => void;
  readonly #onPageLoad: () => void;
  #documentSeq = 0;
  #nextId = 1;

  constructor(
    private readonly page: Page,
    origin: string,
    private readonly filter: (method: string, path: string, category: RequestCategory) => boolean = () => true,
  ) {
    this.#origin = new URL(origin).origin;
    this.#startedAt = Date.now();
    this.#lastActivityAt = this.#startedAt;

    this.#onRequest = (request) => {
      const url = new URL(request.url());
      const external = url.origin !== this.#origin;
      if (external && !url.protocol.startsWith('http')) return;
      const sanitized = external ? `${url.origin}${url.pathname}` : sanitizePath(`${url.pathname}${url.search}`);
      const resourceType = request.resourceType();
      const category = external ? 'external' : categorizeRequest(request.method(), sanitized, resourceType);
      if (!this.filter(request.method(), sanitized, category)) return;
      const now = Date.now();
      this.#lastActivityAt = now;
      if (resourceType === 'document' && request.isNavigationRequest()) {
        this.#documentSeq += 1;
      }
      const entry: RecordedRequest = {
        id: this.#nextId++,
        method: request.method(),
        path: sanitized,
        category,
        resourceType,
        redirectedFrom: request.redirectedFrom() !== null,
        startMs: now - this.#startedAt,
        endMs: null,
        status: null,
        failed: false,
        cancelled: false,
      };
      this.#requests.push(entry);
      this.#byRequest.set(request, entry);
      this.#docSeqByRequest.set(request, this.#documentSeq);
      // Another origin's page settles on its own terms; its requests are counted, not awaited.
      if (!external) this.#inFlight.add(request);
    };

    this.#onResponse = (response) => {
      const entry = this.#byRequest.get(response.request());
      if (entry) entry.status = response.status();
      this.#lastActivityAt = Date.now();
    };

    this.#onFinished = (request) => {
      const now = Date.now();
      const entry = this.#byRequest.get(request);
      if (entry) {
        entry.endMs = now - this.#startedAt;
        this.#lastCompletedMs = Math.max(this.#lastCompletedMs ?? 0, entry.endMs);
      }
      this.#lastActivityAt = now;
      this.#inFlight.delete(request);
    };

    this.#onFailed = (request) => {
      const now = Date.now();
      const entry = this.#byRequest.get(request);
      if (entry) {
        entry.endMs = now - this.#startedAt;
        entry.failed = true;
        this.#lastCompletedMs = Math.max(this.#lastCompletedMs ?? 0, entry.endMs);
        const text = request.failure()?.errorText ?? '';
        if (/ABORTED/i.test(text)) entry.cancelled = true;
      }
      this.#lastActivityAt = now;
      this.#inFlight.delete(request);
    };

    this.#onDocumentLoad = () => {
      // Full-document loads/reloads discard abandoned fetches from the previous
      // document without always firing `requestfailed`; keep every request from
      // the current document in flight.
      for (const req of [...this.#inFlight]) {
        const docSeq = this.#docSeqByRequest.get(req);
        if (docSeq !== undefined && docSeq < this.#documentSeq) {
          this.#inFlight.delete(req);
        }
      }
      this.#lastActivityAt = Date.now();
    };

    this.#onPageLoad = () => {
      // Chromium can drop or fulfill a cached font request across `location.replace`
      // without firing `requestfinished`/`requestfailed`; once `load` completes,
      // clear any orphaned `font` entry with no response while keeping all
      // `fetch`/`xhr`/`script`/`document` requests strictly tracked.
      for (const req of [...this.#inFlight]) {
        const entry = this.#byRequest.get(req);
        if (entry && entry.resourceType === 'font' && entry.status === null) {
          this.#inFlight.delete(req);
        }
      }
      this.#lastActivityAt = Date.now();
    };

    page.on('request', this.#onRequest);
    page.on('response', this.#onResponse);
    page.on('requestfinished', this.#onFinished);
    page.on('requestfailed', this.#onFailed);
    page.on('domcontentloaded', this.#onDocumentLoad);
    page.on('load', this.#onPageLoad);
  }

  /** Clear recorded entries and restart elapsed timing for a fresh interaction. */
  reset(): void {
    const now = Date.now();
    this.#startedAt = now;
    this.#lastActivityAt = now;
    this.#firstUsefulRenderMs = null;
    this.#lastCompletedMs = null;
    this.#settledMs = null;
    this.#requests.length = 0;
    this.#inFlight.clear();
    this.#byRequest.clear();
    this.#docSeqByRequest.clear();
  }

  /** Record the moment useful rendered content first appears. */
  markFirstUsefulRender(): number {
    if (this.#firstUsefulRenderMs === null) {
      this.#firstUsefulRenderMs = Date.now() - this.#startedAt;
    }
    return this.#firstUsefulRenderMs;
  }

  /**
   * Wait until all tracked requests are finished, `settlePredicate` (if given)
   * returns true, and no request event arrived for `quietMs` (default 650ms,
   * exceeding the 500ms second retry backoff). Records `lastCompletedMs`
   * separately from `settledMs`.
   */
  async waitForSettled(quietMs = 650, timeoutMs = 10_000, settlePredicate?: () => boolean): Promise<number> {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const ready = settlePredicate ? settlePredicate() : true;
      if (ready && this.#inFlight.size === 0 && Date.now() - this.#lastActivityAt >= quietMs) {
        this.#settledMs = Date.now() - this.#startedAt;
        return this.#settledMs;
      }
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    const stuck = [...this.#inFlight].map((req) => {
      const entry = this.#byRequest.get(req);
      return entry ? `${entry.method} ${entry.path} (${entry.resourceType}, status=${entry.status})` : req.url();
    });
    throw new Error(
      `SpaRequestRecorder did not settle within ${timeoutMs}ms (${this.#inFlight.size} in flight: ${stuck.join(', ')})`,
    );
  }

  /** Snapshot all recorded requests in start order. */
  all(): readonly RecordedRequest[] {
    return [...this.#requests];
  }

  /** Return requests belonging to a specific category. */
  byCategory(category: RequestCategory): readonly RecordedRequest[] {
    return this.#requests.filter((entry) => entry.category === category);
  }

  /** Count recorded requests matching exact `method` and sanitized `path`. */
  count(method: string, path: string): number {
    return this.#requests.filter((entry) => entry.method === method && entry.path === path).length;
  }

  /** Group recorded requests (or a filtered category) into sequential waves. */
  waves(gapToleranceMs = 0, category?: RequestCategory): RecordedWave[] {
    const items = category ? this.byCategory(category) : this.#requests;
    return computeWaves(items, gapToleranceMs);
  }

  /** Diagnostic timing and count summary (redacted; never carries credentials or bodies). */
  summary(): RecorderSummary {
    return {
      firstUsefulRenderMs: this.#firstUsefulRenderMs,
      lastCompletedMs: this.#lastCompletedMs,
      settledMs: this.#settledMs,
      moduleCount: this.byCategory('module').length,
      assetCount: this.byCategory('asset').length,
      sessionCount: this.byCategory('session').length,
      productCount: this.byCategory('product').length,
      redirectedCount: this.#requests.filter((entry) => entry.redirectedFrom).length,
      httpErrorCount: this.#requests.filter((entry) => entry.status !== null && entry.status >= 400).length,
      failedCount: this.#requests.filter((entry) => entry.failed).length,
      cancelledCount: this.#requests.filter((entry) => entry.cancelled).length,
      productWaves: this.waves(0, 'product'),
    };
  }

  /** Assert exact or bounded selected-session request count. */
  assertSessionBudget(maxRequests: number): void {
    const sessions = this.byCategory('session');
    if (sessions.length > maxRequests) {
      throw new Error(
        `Expected at most ${maxRequests} selected-session requests, saw ${sessions.length}: ${sessions.map((r) => `${r.method} ${sanitizePath(r.path)}`).join(', ')}`,
      );
    }
  }

  /** Assert product request count, wave count, required paths, parallel starts, and forbidden substrings. */
  assertProductBudget(expectation: BudgetExpectation): void {
    assertRequestBudget(this.byCategory('product'), expectation);
  }

  /** Stop listening to the page. */
  dispose(): void {
    this.page.off('request', this.#onRequest);
    this.page.off('response', this.#onResponse);
    this.page.off('requestfinished', this.#onFinished);
    this.page.off('requestfailed', this.#onFailed);
    this.page.off('domcontentloaded', this.#onDocumentLoad);
    this.page.off('load', this.#onPageLoad);
  }
}

/** Partition timing records into sequential waves (pure helper for unit self-validation). */
export function computeWaves(requests: readonly RecordedRequest[], gapToleranceMs = 0): RecordedWave[] {
  const ordered = [...requests].sort((a, b) => a.startMs - b.startMs || a.id - b.id);
  const waves: Array<{ startMs: number; endMs: number; requests: RecordedRequest[] }> = [];
  for (const request of ordered) {
    const end = request.endMs ?? request.startMs;
    const current = waves[waves.length - 1];
    if (!current || request.startMs >= current.endMs + gapToleranceMs) {
      waves.push({ startMs: request.startMs, endMs: end, requests: [request] });
    } else {
      current.endMs = Math.max(current.endMs, end);
      current.requests.push(request);
    }
  }
  return waves;
}

/** Assert two recorded request intervals overlap in wall time (`max(start) < min(end)`). */
export function assertIntervalsOverlap(first: RecordedRequest, second: RecordedRequest, label = 'requests'): void {
  const latestStart = Math.max(first.startMs, second.startMs);
  const earliestEnd = Math.min(first.endMs ?? Number.POSITIVE_INFINITY, second.endMs ?? Number.POSITIVE_INFINITY);
  if (latestStart >= earliestEnd) {
    throw new Error(
      `Expected ${label} to overlap, but ${sanitizePath(first.path)} [${first.startMs}..${first.endMs}] and ${sanitizePath(second.path)} [${second.startMs}..${second.endMs}] did not`,
    );
  }
}

/**
 * Validate a recorded request slice against an explicit request/wave budget
 * and optional parallel-start overlap check (catching sequential pairs even
 * when a long-running sibling bridges their wave interval).
 */
export function assertRequestBudget(requests: readonly RecordedRequest[], expectation: BudgetExpectation): void {
  if (expectation.maxRequests !== undefined && requests.length > expectation.maxRequests) {
    throw new Error(
      `Expected at most ${expectation.maxRequests} requests, saw ${requests.length}: ${requests.map((r) => `${r.method} ${sanitizePath(r.path)}`).join(', ')}`,
    );
  }
  const waves = computeWaves(requests, 0);
  if (expectation.maxWaves !== undefined && waves.length > expectation.maxWaves) {
    throw new Error(
      `Expected at most ${expectation.maxWaves} sequential waves, saw ${waves.length}: ${waves.map((w, i) => `wave${i + 1}=[${w.requests.map((r) => sanitizePath(r.path)).join(', ')}]`).join(' -> ')}`,
    );
  }
  for (const required of expectation.requiredPaths ?? []) {
    if (!requests.some((r) => r.path === required)) {
      throw new Error(`Missing required request path ${sanitizePath(required)}`);
    }
  }
  for (const forbidden of expectation.forbiddenSubstrings ?? []) {
    const hit = requests.find((r) => r.path.includes(forbidden));
    if (hit) {
      throw new Error(`Unexpected forbidden request matching "${forbidden}": ${hit.method} ${sanitizePath(hit.path)}`);
    }
  }
  if (expectation.parallelPaths && expectation.parallelPaths.length > 1) {
    const matched = expectation.parallelPaths.map((target) => {
      const hit = requests.find((r) => r.path === target);
      if (!hit) throw new Error(`Missing parallel request path ${sanitizePath(target)}`);
      return hit;
    });
    const earliestEnd = Math.min(...matched.map((r) => r.endMs ?? Number.POSITIVE_INFINITY));
    const latestStart = Math.max(...matched.map((r) => r.startMs));
    if (latestStart >= earliestEnd) {
      throw new Error(
        `Expected parallel overlap, but request started at ${latestStart}ms after earliest sibling ended at ${earliestEnd}ms`,
      );
    }
  }
}
