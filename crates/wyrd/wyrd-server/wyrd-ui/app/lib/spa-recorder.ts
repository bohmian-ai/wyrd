/**
 * Reusable Chromium timing and request recorder for SPA budget verification.
 * Captures every request's start/end timing, status, cancellation, retries,
 * and computed sequential browser waves before preload or navigation begins.
 */
import type { Page, Request } from 'playwright';

export type RecordedRequest = {
  readonly id: number;
  readonly method: string;
  readonly path: string;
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

/** Records HTTP requests against a Playwright `Page` for budget and wave assertions. */
export class SpaRequestRecorder {
  readonly #origin: string;
  readonly #startedAt: number;
  readonly #requests: RecordedRequest[] = [];
  readonly #byRequest = new Map<Request, RecordedRequest>();
  readonly #onRequest: (request: Request) => void;
  readonly #onResponse: (response: { request(): Request; status(): number }) => void;
  readonly #onFinished: (request: Request) => void;
  readonly #onFailed: (request: Request) => void;
  #nextId = 1;

  constructor(
    private readonly page: Page,
    origin: string,
    private readonly filter: (method: string, path: string) => boolean = () => true,
  ) {
    this.#origin = new URL(origin).origin;
    this.#startedAt = Date.now();

    this.#onRequest = (request) => {
      const url = new URL(request.url());
      if (url.origin !== this.#origin) return;
      const path = `${url.pathname}${url.search}`;
      if (!this.filter(request.method(), path)) return;
      const entry: RecordedRequest = {
        id: this.#nextId++,
        method: request.method(),
        path,
        startMs: Date.now() - this.#startedAt,
        endMs: null,
        status: null,
        failed: false,
        cancelled: false,
      };
      this.#requests.push(entry);
      this.#byRequest.set(request, entry);
    };

    this.#onResponse = (response) => {
      const entry = this.#byRequest.get(response.request());
      if (entry) entry.status = response.status();
    };

    this.#onFinished = (request) => {
      const entry = this.#byRequest.get(request);
      if (entry) entry.endMs = Date.now() - this.#startedAt;
    };

    this.#onFailed = (request) => {
      const entry = this.#byRequest.get(request);
      if (!entry) return;
      entry.endMs = Date.now() - this.#startedAt;
      entry.failed = true;
      const text = request.failure()?.errorText ?? '';
      if (/ABORTED/i.test(text)) entry.cancelled = true;
    };

    page.on('request', this.#onRequest);
    page.on('response', this.#onResponse);
    page.on('requestfinished', this.#onFinished);
    page.on('requestfailed', this.#onFailed);
  }

  /** Clear recorded entries to begin a fresh measurement interval. */
  reset(): void {
    this.#requests.length = 0;
    this.#byRequest.clear();
  }

  /** Snapshot all recorded requests in start order. */
  all(): readonly RecordedRequest[] {
    return [...this.#requests];
  }

  /** Count recorded requests matching `method` and `pathPrefix`. */
  count(method: string, path: string): number {
    return this.#requests.filter((entry) => entry.method === method && entry.path === path).length;
  }

  /**
   * Group recorded requests into sequential waves: requests whose start times
   * overlap an active interval belong to the same wave; a request starting
   * after every prior request has completed begins a new wave.
   */
  waves(gapToleranceMs = 0): RecordedWave[] {
    return computeWaves(this.#requests, gapToleranceMs);
  }

  /** Stop listening to the page. */
  dispose(): void {
    this.page.off('request', this.#onRequest);
    this.page.off('response', this.#onResponse);
    this.page.off('requestfinished', this.#onFinished);
    this.page.off('requestfailed', this.#onFailed);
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
