/**
 * Request interception for browser journeys: hold one request before or after
 * the real server answers, answer some requests with a problem, and hold only
 * the page's own read of a fully delivered response body.
 */
import type { Page, Request, Route } from 'playwright';

export type RequestMatch = (request: Request) => boolean;

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (cause: unknown) => void;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

/** Match requests by method, path ending, and text the serialized body must contain. */
export function requestTo(method: string, pathEnd: string, ...bodyParts: readonly string[]): RequestMatch {
  return (request) =>
    request.method() === method &&
    new URL(request.url()).pathname.endsWith(pathEnd) &&
    bodyParts.every((part) => (request.postData() ?? '').includes(part));
}

/** Handle the next `times` matching requests, then stop intercepting. */
export async function intercept(
  page: Page,
  match: RequestMatch,
  handle: (route: Route) => Promise<void>,
  times = Number.POSITIVE_INFINITY,
): Promise<{ readonly hits: () => number; readonly stop: () => Promise<void> }> {
  let hits = 0;
  const handler = async (route: Route) => {
    if (hits >= times || !match(route.request())) {
      await route.fallback();
      return;
    }
    hits += 1;
    await handle(route);
  };
  await page.route('**/*', handler);
  return { hits: () => hits, stop: () => page.unroute('**/*', handler) };
}

/** Answer a request with a problem document instead of forwarding it. */
export function answerProblem(status: number, code: string, title = 'Injected fault') {
  return (route: Route) =>
    route.fulfill({
      status,
      contentType: 'application/problem+json',
      body: JSON.stringify({ code, status, title, detail: 'Injected by the browser journey' }),
    });
}

/** Let the server finish a request, then lose its reply on the way back. */
export async function loseReply(route: Route): Promise<void> {
  const response = await route.fetch();
  if (!response.ok()) throw new Error(`the server refused the request: ${response.status()} ${await response.text()}`);
  await route.abort('failed');
}

/** Hold the next matching request before it reaches the server. */
export async function holdRequest(page: Page, match: RequestMatch) {
  const arrived = deferred<void>();
  const gate = deferred<void>();
  await intercept(
    page,
    match,
    async (route) => {
      arrived.resolve();
      await gate.promise;
      // A request the page already abandoned can no longer be continued.
      await route.continue().catch(() => {});
    },
    1,
  );
  return { arrived: arrived.promise, release: () => gate.resolve() };
}

export type DeliveryOutcome = 'received' | 'aborted' | 'failed';

/**
 * Forward the next matching request to the real server and hold its answer
 * before Chromium sees it. `outcome` comes only from Chromium's own events for
 * that request: `aborted` needs a native abort, and any other failure is
 * `failed`, so a broken delivery never passes for a cancellation.
 */
export async function holdResponse(page: Page, match: RequestMatch) {
  const fetched = deferred<{ status: number; body: string }>();
  const outcome = deferred<DeliveryOutcome>();
  const gate = deferred<void>();
  await intercept(
    page,
    match,
    async (route) => {
      const request = route.request();
      const onFinished = (finished: Request) => {
        if (finished === request) outcome.resolve('received');
      };
      const onFailed = (failed: Request) => {
        if (failed !== request) return;
        outcome.resolve(/ABORTED/i.test(failed.failure()?.errorText ?? '') ? 'aborted' : 'failed');
      };
      page.on('requestfinished', onFinished);
      page.on('requestfailed', onFailed);
      void outcome.promise.then(() => {
        page.off('requestfinished', onFinished);
        page.off('requestfailed', onFailed);
      });
      try {
        const response = await route.fetch();
        const body = await response.text();
        fetched.resolve({ status: response.status(), body });
        await gate.promise;
        // An already abandoned request refuses this; its own event settled `outcome`.
        await route.fulfill({ response, body }).catch(() => {});
      } catch (cause) {
        fetched.reject(cause);
        await route.abort('failed').catch(() => {});
      }
    },
    1,
  );
  return { fetched: fetched.promise, outcome: outcome.promise, release: () => gate.resolve() };
}

/** What the page's own `fetch` and JSON parser did with the one gated request. */
export type BodyGateState = {
  readonly matched: number;
  readonly requestBody: string | null;
  readonly status: number | null;
  readonly body: string | null;
  /** Whether the request's signal had aborted by the time its whole body was read. */
  readonly abortedAtBody: boolean | null;
  /** Whether the request's signal has aborted at any time so far. */
  readonly signalAborted: boolean;
  /** The name of the error the native fetch or body read rejected with. */
  readonly error: string | null;
  readonly released: boolean;
  /** Whether the production HTTP layer parsed the exact gated body after release. */
  readonly parsed: boolean;
};

type BodyGateWindow = Window & {
  __bodyGate?: { state: { -readonly [K in keyof BodyGateState]: BodyGateState[K] }; release: () => void };
};

/**
 * Install, before any page script runs, a gate on the first request to `path`
 * whose body contains every one of `bodyParts`. The genuine request keeps its
 * method, body, credentials and signal; Chromium receives and reads the whole
 * real body; only the promise handed to the page's parser waits for release.
 */
export async function installBodyGate(
  page: Page,
  match: { readonly path: string; readonly bodyParts: readonly string[] },
) {
  await page.addInitScript(({ path, bodyParts }) => {
    const nativeFetch = window.fetch.bind(window);
    const nativeParse = JSON.parse;
    const state: NonNullable<BodyGateWindow['__bodyGate']>['state'] = {
      matched: 0,
      requestBody: null,
      status: null,
      body: null,
      abortedAtBody: null,
      signalAborted: false,
      error: null,
      released: false,
      parsed: false,
    };
    let open = () => {};
    const gate = new Promise<void>((resolve) => {
      open = resolve;
    });
    (window as BodyGateWindow).__bodyGate = {
      state,
      release: () => {
        state.released = true;
        open();
      },
    };
    JSON.parse = (text: string, reviver?: Parameters<typeof nativeParse>[1]) => {
      const value = nativeParse(text, reviver);
      if (state.released && text === state.body) state.parsed = true;
      return value;
    };
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), window.location.href);
      const body = typeof init?.body === 'string' ? init.body : '';
      if (state.matched > 0 || url.pathname !== path || !bodyParts.every((part) => body.includes(part))) {
        return nativeFetch(input, init);
      }
      state.matched += 1;
      state.requestBody = body;
      const signal = init?.signal ?? null;
      signal?.addEventListener('abort', () => {
        state.signalAborted = true;
      });
      const record = (cause: unknown): never => {
        state.error = cause instanceof Error || cause instanceof DOMException ? cause.name : String(cause);
        throw cause;
      };
      const response = await nativeFetch(input, init).catch(record);
      const readText = response.text.bind(response);
      response.text = async () => {
        const text = await readText().catch(record);
        state.status = response.status;
        state.abortedAtBody = signal?.aborted ?? false;
        state.body = text;
        await gate;
        return text;
      };
      return response;
    };
  }, match);

  return {
    /** The gate in the document now loaded; a replaced document has a new, unused gate. */
    state: (): Promise<BodyGateState> =>
      page.evaluate(() => {
        const gate = (window as BodyGateWindow).__bodyGate;
        if (!gate) throw new Error('the response body gate is not installed in this document');
        return { ...gate.state };
      }),
    release: (): Promise<void> =>
      page.evaluate(() => {
        const gate = (window as BodyGateWindow).__bodyGate;
        if (!gate) throw new Error('the response body gate is not installed in this document');
        gate.release();
      }),
  };
}
