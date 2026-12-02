// A team registers a browser application, relays batches, and manages source
// maps from Node: each event is stored once, a relay that does not run as the
// application's Service is refused, and uploaded source maps stay private.
// Collected events are explored over HTTP in the Wyrd UI.
import { expect, vi } from "vitest";

import { Rum, type RumBatch, type RumEvent, WyrdClient, WyrdError } from "wyrd-ai";

import { runtimeAccount, serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

const test = serverTest();

/** The minified asset the error stack runs in. */
const ASSET = "https://shop.example/assets/app.js";

/** `function add(a,b){return a+b}` minified onto line 1; column 11 is `add`. */
const MAP = new TextEncoder().encode(
  '{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://","names":["add"],' +
    '"mappings":"AAAA,UAAAA,iBACE;","sourcesContent":["secret source"]}',
);

/** A fresh UUIDv7, the identity the server requires of batches and events. */
function uuid7(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  const ms = BigInt(Date.now());
  for (let i = 0; i < 6; i++) {
    bytes[i] = Number((ms >> BigInt(8 * (5 - i))) & 0xffn);
  }
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** An uncaught `TypeError` event thrown at `ASSET` line 1, column 11. */
function typeError(eventId = uuid7()): RumEvent {
  return {
    event_id: eventId,
    session_id: uuid7(),
    view_id: null,
    sequence: 1,
    client_time: new Date().toISOString(),
    user_id: null,
    kind: "error",
    error: {
      source: "error",
      type: "TypeError",
      message: "b is undefined",
      stack: `TypeError: b is undefined\n    at add (${ASSET}:1:11)`,
    },
  };
}

/** A production batch of `events` from the bootstrapped Service's release. */
function batch(events: RumEvent[], batchId = uuid7()): RumBatch {
  return {
    batch_id: batchId,
    release: "1.0.0",
    environment: "production",
    sample_rate: 1,
    sdk: { name: "wyrd-browser", version: "0.1.0" },
    events,
  };
}

/** A RUM client acting as `key`. */
async function rumAs(key: string): Promise<Rum> {
  return Rum.connect({ client: WyrdClient.connect({ credential: key }) });
}

/** The stable code `call` is refused with. */
async function refusal(call: Promise<unknown>): Promise<string> {
  const error = await call.then(
    () => undefined,
    (thrown: unknown) => thrown,
  );
  expect(error).toBeInstanceOf(WyrdError);
  return (error as WyrdError).code;
}

test("batches land once and source maps upload privately and delete", async ({ server }) => {
  const key = server.bootstrapService(["admin"], "rum_admin");
  const rum = await rumAs(key);
  const application = await rum.putApplication("storefront", { service: "rum_admin", environments: ["production"] });
  expect(application.service).toBe("rum_admin");
  expect((await rum.applications()).applications.map((each) => each.name)).toEqual(["storefront"]);

  const eventId = uuid7();
  const first = batch([typeError(eventId)]);
  expect(await rum.ingest("storefront", first)).toMatchObject({ accepted: 1, duplicates: 0 });
  expect(await rum.ingest("storefront", first)).toMatchObject({ accepted: 1, duplicates: 0 });
  expect(await rum.ingest("storefront", batch([typeError(eventId)]))).toMatchObject({ accepted: 0, duplicates: 1 });

  const artifact = await rum.uploadSource(
    "storefront",
    { release: "1.0.0", minified_path: "/assets/app.js", debug_id: null },
    MAP,
  );
  expect((await rum.sources("storefront")).artifacts.map((each) => each.artifact_id)).toEqual([artifact.artifact_id]);
  expect(JSON.stringify(artifact)).not.toContain("secret source");
  await rum.deleteSource("storefront", artifact.artifact_id);
  expect((await rum.sources("storefront")).artifacts).toEqual([]);
});

test("relays outside the Service and invalid input are refused", async ({ server }) => {
  const key = server.bootstrapService(["admin"], "rum_owner");
  const rum = await rumAs(key);
  await rum.putApplication("checkout", { service: "rum_owner", environments: ["production"] });

  const runtime = await runtimeAccount({ kind: "Service", name: "rum_owner" }, WyrdClient.connect({ credential: key }));
  expect(await refusal((await rumAs(runtime.key)).ingest("checkout", batch([typeError()])))).toBe(
    "WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED",
  );
  expect(await refusal(rum.ingest("checkout", { ...batch([typeError()]), environment: "staging" }))).toBe(
    "WYRD_RUM_400_INVALID_REQUEST",
  );
  expect(await refusal(rum.ingest("checkout", { batch_id: "not-a-uuid" } as unknown as RumBatch))).toBe(
    "WYRD_SPEC_400_VALIDATION",
  );
  expect(await refusal(rum.application("absent"))).toBe("WYRD_RUM_404_NOT_FOUND");
});
