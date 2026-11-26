import { readFileSync } from "node:fs";

import { afterEach, beforeEach, expect, test, vi } from "vitest";

type VitalCallback = (metric: { name: string; value: number; id: string }) => void;
const vitals = vi.hoisted(() => ({ callbacks: new Map<string, VitalCallback>() }));

vi.mock("web-vitals", () => ({
  onLCP: (callback: VitalCallback) => vitals.callbacks.set("LCP", callback),
  onINP: (callback: VitalCallback) => vitals.callbacks.set("INP", callback),
  onCLS: (callback: VitalCallback) => vitals.callbacks.set("CLS", callback),
}));

import { type BrowserRumOptions, initBrowserRum, type RumBatch } from "../../src/browser.js";

/** One request the fake network saw. */
type Sent = { url: string; headers: Headers; body: string | undefined };

/** The fake page: its network, relay answers and dispatched window events. */
let sent: Sent[];
let relayAnswers: Array<number | "network" | "hang">;
let page: EventTarget;

/** Installs a fresh fake browser page at `href`. */
function installPage(href: string, supported: string[] = ["largest-contentful-paint", "event", "layout-shift"]) {
  sent = [];
  relayAnswers = [];
  page = new EventTarget();
  const current = { href };
  const location = {
    get href() {
      return current.href;
    },
    get origin() {
      return new URL(current.href).origin;
    },
  };
  const store = new Map<string, string>();
  vi.stubGlobal("location", location);
  vi.stubGlobal("history", {
    pushState: (_state: unknown, _unused: string, url?: string | URL | null) => {
      if (url !== undefined && url !== null) {
        current.href = new URL(String(url), current.href).href;
      }
    },
    replaceState: () => undefined,
  });
  vi.stubGlobal("document", { visibilityState: "visible" });
  vi.stubGlobal("sessionStorage", {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => store.set(key, value),
  });
  vi.stubGlobal("addEventListener", page.addEventListener.bind(page));
  vi.stubGlobal("PerformanceObserver", Object.assign(class {}, { supportedEntryTypes: supported }));
  vi.stubGlobal(
    "ErrorEvent",
    class extends Event {
      readonly error: unknown;
      readonly message: string;
      constructor(type: string, init: { error?: unknown; message?: string }) {
        super(type);
        this.error = init.error;
        this.message = init.message ?? "";
      }
    },
  );
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const url = input instanceof Request ? input.url : String(input);
    sent.push({ url, headers: new Headers(init?.headers), body: init?.body as string | undefined });
    if (url.endsWith("/rum")) {
      const answer = relayAnswers.shift() ?? 202;
      if (answer === "network") {
        throw new TypeError("network down");
      }
      if (answer === "hang") {
        return new Promise(() => undefined);
      }
      return new Response(null, { status: answer });
    }
    return new Response("{}", { status: 200 });
  });
}

/** The batches posted to the relay, parsed. */
function batches(): RumBatch[] {
  return sent.filter((request) => request.url.endsWith("/rum")).map((request) => JSON.parse(request.body ?? "{}"));
}

const base: BrowserRumOptions = { endpoint: "/rum", release: "1.4.2", environment: "production" };

beforeEach(() => {
  vi.useFakeTimers();
  vitals.callbacks.clear();
  installPage("https://shop.example.com/cart?coupon=secret#top");
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

test("the browser entry imports no native addon, Node API or Wyrd client", () => {
  const source = readFileSync(new URL("../../src/browser.ts", import.meta.url), "utf8");
  const imports = [...source.matchAll(/^import (type )?.* from "([^"]+)";$/gm)].map((match) => [
    match[2],
    match[1] === "type ",
  ]);
  expect(imports).toEqual([
    ["web-vitals", false],
    ["./card-types.js", true],
  ]);
  const wire = readFileSync(new URL("../../src/card-types.ts", import.meta.url), "utf8");
  expect(wire).not.toMatch(/^import /m);
});

test("collects views, resources, errors and actions into one batch at the relay", async () => {
  const rum = initBrowserRum(base);
  await fetch("https://shop.example.com/api/items?page=2");
  await vi.advanceTimersByTimeAsync(0);
  history.pushState(null, "", "/checkout?step=1");
  page.dispatchEvent(new ErrorEvent("error", { error: new TypeError("boom") }));
  rum.addAction("place_order", { durationMs: 12 });
  await vi.advanceTimersByTimeAsync(5_000);

  const [batch] = batches();
  expect(batch.release).toBe("1.4.2");
  expect(batch.environment).toBe("production");
  expect(batch.sample_rate).toBe(1);
  expect(batch.batch_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  expect(batch.events.map((event) => event.kind)).toEqual(["view", "resource", "view", "error", "action"]);
  const [initial, resource, routeChange, error, action] = batch.events;
  expect(initial).toMatchObject({ view: { name: "/cart", loading_type: "initial" } });
  expect(routeChange).toMatchObject({ view: { name: "/checkout", loading_type: "route_change" } });
  expect(resource).toMatchObject({
    view_id: initial.view_id,
    resource: { initiator: "fetch", method: "GET", url: "https://shop.example.com/api/items", status_code: 200 },
  });
  expect(resource.kind === "resource" && resource.resource.trace_id).toBeNull();
  expect(error).toMatchObject({ view_id: routeChange.view_id, error: { source: "error", type: "TypeError" } });
  expect(action).toMatchObject({ action: { name: "place_order", duration_ms: 12 } });
  expect(new Set(batch.events.map((event) => event.session_id)).size).toBe(1);
  expect(batch.events.map((event) => event.sequence)).toEqual([1, 2, 3, 4, 5]);
  expect(JSON.stringify(batch)).not.toContain("secret");
  expect(JSON.stringify(batch)).not.toContain("page=2");
  expect(rum.diagnostics()).toMatchObject({ delivered: 5, queued: 0, in_flight: 0 });
});

test("only configured trace targets receive W3C trace context", async () => {
  initBrowserRum({
    ...base,
    traceTargets: ["https://shop.example.com", { origin: "https://api.example.com", pathPrefix: "/v1/" }],
  });
  await fetch("/api/items");
  await fetch("https://api.example.com/v1/orders");
  await fetch("https://api.example.com/internal");
  await fetch("https://cdn.third-party.net/lib.js");
  await vi.advanceTimersByTimeAsync(5_000);

  const header = (suffix: string) => sent.find((request) => request.url.endsWith(suffix))?.headers.get("traceparent");
  expect(header("/api/items")).toMatch(/^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/);
  expect(header("/v1/orders")).toMatch(/^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/);
  expect(header("/internal")).toBeNull();
  expect(header("/lib.js")).toBeNull();
  expect(sent.find((request) => request.url.endsWith("/rum"))?.headers.get("traceparent")).toBeNull();

  const resources = batches()[0].events.flatMap((event) => (event.kind === "resource" ? [event.resource] : []));
  const items = resources.find((resource) => resource.url.endsWith("/api/items"));
  expect(items?.trace_id).toBe(header("/api/items")?.split("-")[1]);
  expect(items?.span_id).toBe(header("/api/items")?.split("-")[2]);
  const untraced = resources.find((resource) => resource.url.endsWith("/lib.js"));
  expect(untraced).toMatchObject({ outcome: "ok", status_code: 200 });
  expect(untraced?.trace_id).toBeNull();
});

test("a stopped collector records nothing until started, and clear drops queued events", async () => {
  const rum = initBrowserRum({ ...base, initialState: "stopped" });
  await fetch("/api/before-start");
  rum.addAction("ignored");
  await vi.advanceTimersByTimeAsync(10_000);
  expect(batches()).toEqual([]);
  expect(rum.diagnostics()).toMatchObject({ state: "stopped", queued: 0 });

  rum.start();
  rum.addAction("kept");
  rum.stop();
  await fetch("/api/while-stopped");
  await vi.advanceTimersByTimeAsync(10_000);
  expect(batches()).toEqual([]);
  expect(rum.diagnostics()).toMatchObject({ state: "stopped", queued: 2 });

  rum.clear();
  expect(rum.diagnostics()).toMatchObject({ queued: 0, dropped: { cleared: 2 } });
  rum.start();
  rum.addAction("after_restart");
  await vi.advanceTimersByTimeAsync(5_000);
  const kinds = batches().flatMap((batch) =>
    batch.events.map((event) => (event.kind === "action" ? event.action.name : event.kind)),
  );
  expect(kinds).toEqual(["after_restart"]);
});

test("a stopped collector sends nothing when the page hides, and delivers its queue once after restart", async () => {
  const rum = initBrowserRum(base);
  rum.addAction("queued");
  rum.stop();
  vi.stubGlobal("document", { visibilityState: "hidden" });
  page.dispatchEvent(new Event("visibilitychange"));
  page.dispatchEvent(new Event("pagehide"));
  await vi.advanceTimersByTimeAsync(10_000);
  expect(batches()).toEqual([]);
  expect(rum.diagnostics()).toMatchObject({ state: "stopped", queued: 2 });

  rum.start();
  await vi.advanceTimersByTimeAsync(0);
  page.dispatchEvent(new Event("pagehide"));
  await vi.advanceTimersByTimeAsync(10_000);
  const kinds = batches().flatMap((batch) => batch.events.map((event) => event.kind));
  expect(kinds).toEqual(["view", "action"]);

  rum.addAction("cleared");
  rum.stop();
  rum.clear();
  page.dispatchEvent(new Event("pagehide"));
  rum.start();
  page.dispatchEvent(new Event("pagehide"));
  await vi.advanceTimersByTimeAsync(10_000);
  expect(batches()).toHaveLength(1);
});

test("a reused XMLHttpRequest records one resource per request", async () => {
  class FakeXhr extends EventTarget {
    static readonly DONE = 4;
    status = 0;
    readyState = 0;
    open(_method: string, _url: string | URL): void {
      this.readyState = 1;
    }
    send(_body?: unknown): void {}
    setRequestHeader(_name: string, _value: string): void {}
    abort(): void {
      this.finish(0, true);
    }
    finish(status: number, aborted = false): void {
      this.status = status;
      this.readyState = FakeXhr.DONE;
      this.dispatchEvent(new Event(aborted ? "abort" : status === 0 ? "error" : "load"));
      this.dispatchEvent(new Event("loadend"));
    }
  }
  vi.stubGlobal("XMLHttpRequest", FakeXhr);
  const rum = initBrowserRum(base);
  const xhr = new FakeXhr();
  for (const [path, status, aborted] of [
    ["/api/one", 200, false],
    ["/api/two", 201, false],
    ["/api/three", 0, true],
    ["/api/four", 204, false],
  ] as const) {
    xhr.open("GET", path);
    xhr.send();
    xhr.finish(status, aborted);
  }
  xhr.open("GET", "/api/reopened");
  xhr.send();
  // The application reuses the object from its own `loadend` handler, which runs before the SDK's.
  xhr.addEventListener(
    "loadend",
    () => {
      xhr.open("GET", "/api/six");
      xhr.send();
    },
    { once: true },
  );
  xhr.open("GET", "/api/five");
  xhr.send();
  xhr.finish(200);
  xhr.finish(202);
  // The application reuses the object from `onload`: the first request's `loadend` follows while
  // the second is only OPENED, and must not settle it.
  xhr.addEventListener(
    "load",
    () => {
      xhr.open("GET", "/api/eight");
      xhr.send();
    },
    { once: true },
  );
  xhr.open("GET", "/api/seven");
  xhr.send();
  xhr.finish(200);
  await rum.flush();
  expect(
    batches()
      .flatMap((batch) => batch.events)
      .some((event) => event.kind === "resource" && event.resource.url.endsWith("/api/eight")),
  ).toBe(false);
  xhr.finish(201);
  await rum.flush();
  // The application reuses the object from its own `onabort` handler, which runs before the SDK's.
  xhr.addEventListener(
    "abort",
    () => {
      xhr.open("GET", "/api/ten");
      xhr.send();
    },
    { once: true },
  );
  xhr.open("GET", "/api/nine");
  xhr.send();
  xhr.abort();
  await rum.flush();
  expect(
    batches()
      .flatMap((batch) => batch.events)
      .some((event) => event.kind === "resource" && event.resource.url.endsWith("/api/ten")),
  ).toBe(false);
  xhr.finish(204);
  await rum.flush();

  const resources = batches()
    .flatMap((batch) => batch.events)
    .flatMap((event) => (event.kind === "resource" ? [event.resource] : []));
  expect(resources.map((resource) => [new URL(resource.url).pathname, resource.outcome])).toEqual([
    ["/api/one", "ok"],
    ["/api/two", "ok"],
    ["/api/three", "aborted"],
    ["/api/four", "ok"],
    ["/api/reopened", "aborted"],
    ["/api/five", "ok"],
    ["/api/six", "ok"],
    ["/api/seven", "ok"],
    ["/api/eight", "ok"],
    ["/api/nine", "aborted"],
    ["/api/ten", "ok"],
  ]);
  expect(resources.slice(-4).map((resource) => resource.status_code)).toEqual([200, 201, null, 204]);
});

test("sampling, filters and redaction apply before events are queued", async () => {
  const unsampled = initBrowserRum({ ...base, sessionSampleRate: 0, session: { storage: "memory" } });
  unsampled.addAction("never");
  await vi.advanceTimersByTimeAsync(5_000);
  expect(batches()).toEqual([]);
  expect(unsampled.diagnostics()).toMatchObject({ sampled: false, queued: 0 });

  installPage("https://shop.example.com/account/42");
  vi.spyOn(Math, "random").mockReturnValue(0.1);
  const rum = initBrowserRum({
    ...base,
    sessionSampleRate: 0.5,
    session: { storage: "memory" },
    normalizeRoute: (url) => url.pathname.replace(/\/\d+$/, "/:id"),
    beforeSend: (event) => {
      if (event.kind === "action" && event.action.name === "drop_me") {
        return null;
      }
      return event.kind === "error"
        ? { ...event, error: { ...event.error, message: "[redacted]", stack: null } }
        : event;
    },
  });
  rum.addAction("drop_me");
  rum.addError(new Error("card 4111-1111-1111-1111 declined"));
  rum.setUser("customer-7");
  rum.addAction("kept");
  await vi.advanceTimersByTimeAsync(5_000);
  const [batch] = batches();
  expect(batch.sample_rate).toBe(0.5);
  expect(batch.events.map((event) => event.kind)).toEqual(["view", "error", "action"]);
  expect(batch.events[0]).toMatchObject({ view: { name: "/account/:id" } });
  expect(JSON.stringify(batch)).not.toContain("4111");
  expect(batch.events[1].user_id).toBeNull();
  expect(batch.events[2].user_id).toBe("customer-7");
  expect(rum.diagnostics().dropped.filtered).toBe(1);
});

test("the initial view is named by the configured route normalizer and lists vital support", async () => {
  installPage("https://shop.example.com/account/42", []);
  vi.spyOn(Math, "random").mockReturnValue(0);
  initBrowserRum({ ...base, normalizeRoute: (url) => url.pathname.replace(/\/\d+$/, "/:id") });
  await vi.advanceTimersByTimeAsync(5_000);
  expect(batches()[0].events[0]).toMatchObject({
    kind: "view",
    view: { name: "/account/:id", vital_support: { lcp: false, inp: false, cls: false } },
  });
});

test("only the latest queued sample of a view's vital is sent, with its unit", async () => {
  initBrowserRum(base);
  vitals.callbacks.get("LCP")?.({ name: "LCP", value: 900, id: "v5-lcp" });
  vitals.callbacks.get("LCP")?.({ name: "LCP", value: 1400, id: "v5-lcp" });
  vitals.callbacks.get("CLS")?.({ name: "CLS", value: 0.02, id: "v5-cls" });
  await vi.advanceTimersByTimeAsync(5_000);
  const view = batches()[0].events[0];
  const samples = batches()[0].events.flatMap((event) =>
    event.kind === "vital" ? [{ ...event.vital, view_id: event.view_id }] : [],
  );
  expect(samples).toEqual([
    { name: "LCP", value: 1400, unit: "ms", metric_id: "v5-lcp", view_id: view.view_id },
    { name: "CLS", value: 0.02, unit: "unitless", metric_id: "v5-cls", view_id: view.view_id },
  ]);
});

test("retries keep batch and event identity, and failures never block application requests", async () => {
  relayAnswers = ["hang"];
  const rum = initBrowserRum({ ...base, batch: { retryDelayMs: 100 } });
  rum.addAction("first");
  await vi.advanceTimersByTimeAsync(5_000);
  await expect(fetch("/api/still-works")).resolves.toMatchObject({ status: 200 });
  expect(rum.diagnostics()).toMatchObject({ in_flight: 2 });

  installPage("https://shop.example.com/");
  relayAnswers = [503, "network", 202];
  const retried = initBrowserRum({ ...base, batch: { retryDelayMs: 100 } });
  retried.addAction("retry_me");
  await vi.advanceTimersByTimeAsync(5_000);
  expect(retried.diagnostics()).toMatchObject({ failed_attempts: 1, last_failure: "status 503", in_flight: 2 });
  await vi.advanceTimersByTimeAsync(1_000);
  const attempts = batches();
  expect(attempts).toHaveLength(3);
  expect(new Set(attempts.map((batch) => batch.batch_id)).size).toBe(1);
  expect(new Set(attempts.map((batch) => JSON.stringify(batch.events))).size).toBe(1);
  expect(retried.diagnostics()).toMatchObject({ delivered: 2, failed_attempts: 2, in_flight: 0 });
});

test("a retry is not held back by an event queued while its batch was in flight", async () => {
  relayAnswers = [503, 202, 202];
  const rum = initBrowserRum({ ...base, batch: { flushIntervalMs: 60_000, retryDelayMs: 100 } });
  const first = rum.flush();
  rum.addAction("queued_during_flight");
  await first;
  expect(rum.diagnostics()).toMatchObject({ failed_attempts: 1, in_flight: 1, queued: 1 });
  await vi.advanceTimersByTimeAsync(200);
  expect(rum.diagnostics()).toMatchObject({ delivered: 2, in_flight: 0, queued: 0 });
});

test("rejected and exhausted batches are dropped and counted", async () => {
  relayAnswers = [400];
  const rejected = initBrowserRum({ ...base, batch: { maxRetries: 1, retryDelayMs: 10 } });
  await vi.advanceTimersByTimeAsync(5_000);
  expect(rejected.diagnostics()).toMatchObject({ in_flight: 0, dropped: { rejected: 1 } });

  installPage("https://shop.example.com/");
  relayAnswers = [500, 500];
  const exhausted = initBrowserRum({ ...base, batch: { maxRetries: 1, retryDelayMs: 10 } });
  await vi.advanceTimersByTimeAsync(5_000);
  await vi.advanceTimersByTimeAsync(100);
  expect(exhausted.diagnostics()).toMatchObject({ in_flight: 0, dropped: { retries_exhausted: 1 } });
});

test("the queue and batch sizes are bounded", async () => {
  relayAnswers = ["hang"];
  const rum = initBrowserRum({ ...base, batch: { maxEvents: 2, maxQueueEvents: 3 } });
  for (const name of ["a", "b", "c", "d", "e", "f"]) {
    rum.addAction(name);
  }
  await vi.advanceTimersByTimeAsync(0);
  expect(batches()[0].events).toHaveLength(2);
  expect(rum.diagnostics()).toMatchObject({ in_flight: 2, queued: 1, dropped: { queue_full: 4 } });
  rum.addError(new Error("x".repeat(70_000)));
  expect(rum.diagnostics().dropped.oversize).toBe(0);
});

test("a cross-origin endpoint is refused", () => {
  expect(() => initBrowserRum({ ...base, endpoint: "https://collector.example.net/rum" })).toThrow(TypeError);
});

test("an error names the build debug id each injected bundle in its stack registered", async () => {
  vi.spyOn(Math, "random").mockReturnValue(0);
  vi.stubGlobal("__wyrdDebugIds", {
    "Error\n    at https://shop.example.com/assets/app.js:1:120": "01938f3e-0000-7000-8000-0000000000aa",
    "Error\n    at https://cdn.example.com/vendor.js:9:4": "01938f3e-0000-7000-8000-0000000000bb",
  });
  const rum = initBrowserRum(base);
  const thrown = new TypeError("b is undefined");
  thrown.stack = "TypeError: b is undefined\n    at add (https://shop.example.com/assets/app.js:1:11)";
  rum.addError(thrown);
  rum.addError(new Error("no stack file"));
  await vi.advanceTimersByTimeAsync(5_000);
  const errors = batches()[0].events.filter((event) => event.kind === "error");
  expect(errors.map((event) => event.kind === "error" && event.error.debug_ids)).toEqual([
    { "https://shop.example.com/assets/app.js": "01938f3e-0000-7000-8000-0000000000aa" },
    undefined,
  ]);
});
