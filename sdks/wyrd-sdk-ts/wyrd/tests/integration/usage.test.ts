// A tenant administrator reads the tenant's accepted ingress from TypeScript.
import { expect, vi } from "vitest";
import { z } from "zod";

import { Bifrost, type CardTypes, TableConfig, Usage, type UsageQuery, WyrdClient } from "wyrd-ai";

import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

const test = serverTest();

/** An hourly query over the `span` hours ending now. */
function hours(span: number): UsageQuery {
  const now = Date.now();
  return { from: new Date(now - span * 3_600_000).toISOString(), to: new Date(now).toISOString(), granularity: "hour" };
}

test("an administrator reads a provisional report of every source", async ({ server }) => {
  server.projectUsage();
  const report = await (await Usage.connect()).read(hours(2));

  expect(report).toMatchObject({ meter_version: 1, granularity: "hour", provisional: true });
  expect(report.totals.map((total) => total.source)).toEqual([
    "traces",
    "logs",
    "metrics",
    "verification",
    "gateway",
    "custom_data",
    "other_managed",
  ]);
  expect(report.total_bytes).toBe(report.totals.reduce((sum, total) => sum + total.bytes, 0));
  if (report.storage == null) throw new Error("current storage is measured");
  expect(report.storage.stored_bytes).toBeGreaterThanOrEqual(report.storage.standalone_bytes);
  expect(report.storage.provisional).toBe(true);
  expect(report.storage_period.provisional).toBe(true);
  expect(BigInt(report.storage_period.standalone_byte_microseconds) >= 0n).toBe(true);
});

test("an over-long hourly range is refused", async ({ server: _ }) => {
  await expect((await Usage.connect()).read(hours(24 * 40))).rejects.toMatchObject({
    code: "WYRD_SPEC_400_VALIDATION",
  });
});

test("a caller without usage:read is refused", async ({ server }) => {
  const writer = await Usage.connect({
    client: WyrdClient.connect({ credential: server.scopedApiKey("usage_writer", ["cards:read", "cards:write"]) }),
  });
  await expect(writer.read(hours(2))).rejects.toMatchObject({ code: "WYRD_PERMISSION_403_DENIED_RBAC" });
});

test("a member holding only usage:read reads the report but never the rows behind it", async ({ server }) => {
  const client = WyrdClient.connect({ credential: server.scopedApiKey("usage_reader", ["usage:read"]) });
  const report = await (await Usage.connect({ client })).read(hours(2));
  const admins = await (await Usage.connect()).read(hours(2));

  expect(report.totals).toEqual(admins.totals);
  expect(report.storage?.standalone_bytes).toBeTypeOf("number");
  expect(report.storage?.standalone_bytes).toBe(admins.storage?.standalone_bytes);
  const bifrost = await Bifrost.connect({ client });
  for (const table of ["bifrost.system.usage_hourly", "bifrost.storage.objects"]) {
    await expect(bifrost.sql(`SELECT count(*) FROM ${table}`)).rejects.toMatchObject({
      code: "WYRD_PERMISSION_403_DENIED_RBAC",
    });
  }
});

/** The UTC day `at` falls in, as the wire spells a bucket start. */
function dayStart(at: number): string {
  return `${new Date(at).toISOString().slice(0, 10)}T00:00:00Z`;
}

test("written rows read back as exact daily usage of their tenant", async ({ server }) => {
  const client = WyrdClient.connect({
    credential: server.bootstrapServiceInTenant(server.seedTenant("usage-writer"), ["admin"], "usage-admin"),
  });
  const labels = await Bifrost.connect({
    client,
    table: TableConfig.fromJsonSchema("bifrost.datasets.usage_labels", z.object({ label: z.string() })),
  });
  await labels.register();
  const before = Date.now();
  for (const label of ["a", "bb", "ccc"]) {
    labels.insert({ label });
  }
  await labels.flush();
  await labels.shutdown();
  server.projectUsage();

  const query = { from: new Date(before - 86_400_000).toISOString(), to: new Date().toISOString() };
  const report = await (await Usage.connect({ client })).read(query);

  expect(report.granularity).toBe("day");
  expect(report.totals.find((total) => total.source === "custom_data")).toMatchObject({ bytes: 6, rows: 3 });
  const custom = report.buckets.filter((bucket) => bucket.source === "custom_data");
  expect(custom.map(({ bytes, rows }) => ({ bytes, rows }))).toEqual([{ bytes: 6, rows: 3 }]);
  expect([dayStart(before), dayStart(Date.now())]).toContain(custom[0].start);
  expect(report.freshness.pending_summaries).toBe(0);
  expect(report.freshness.last_projected_at).not.toBeNull();
  const other = await (await Usage.connect()).read(query);
  expect(other.totals.find((total) => total.source === "custom_data")).toMatchObject({ bytes: 0, rows: 0 });
});

/** The UTC calendar month `offset` months from this one, as a daily usage range. */
function month(offset: number): UsageQuery {
  const now = new Date();
  const start = (shift: number) => new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() + shift, 1)).toISOString();
  return { from: start(offset), to: start(offset + 1) };
}

/** A platform-plane caller holding `root`'s session, returning each 200 response's JSON. */
async function operator(baseUrl: string, root: string) {
  const exchanged = await fetch(`${baseUrl}/auth/platform/token`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
      subject_token: root,
      subject_token_type: "urn:wyrd:oauth:token-type:api_key",
    }),
  });
  expect(exchanged.status).toBe(200);
  const { access_token: token } = (await exchanged.json()) as { access_token: string };
  return async (method: string, path: string, body: unknown): Promise<Record<string, unknown>> => {
    const response = await fetch(`${baseUrl}${path}`, {
      method,
      headers: { "x-wyrd-access-token": `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    expect(response.status, `${method} ${path}`).toBe(200);
    return (await response.json()) as Record<string, unknown>;
  };
}

test("a priced month is estimated exactly under its pinned revision, never with unknown usage", async ({ server }) => {
  const tenant = server.seedTenant("usage-priced");
  const client = WyrdClient.connect({
    credential: server.bootstrapServiceInTenant(tenant, ["admin"], "usage-priced-admin"),
  });
  const usage = await Usage.connect({ client });
  const platform = await operator(server.baseUrl, server.initializePlatformRoot());
  const scheduled = await platform("PUT", `/platform/tenants/${tenant}/pricing`, {
    schema_version: "1",
    spec: {
      currency: "USD",
      base_fee: "12.50",
      bifrost_ingress: { included_bytes: 0, overage: { amount: "0.25", per_bytes: 1_073_741_824 } },
      object_storage: { included_gib_month: "0", overage_per_gib_month: "0.023" },
    },
  });

  // Pricing applies from the next month, so this month stays unestimated.
  expect((await usage.read(month(0))).estimate).toBeNull();
  const next = await usage.read(month(1));
  expect(next.total_bytes).toBe(0);
  expect(next.storage_period.standalone_byte_microseconds).toBe("0");
  expect(next.estimate).toEqual({
    pricing_revision: scheduled.revision,
    currency: "USD",
    base_amount: "12.5",
    ingress_amount: "0",
    storage_amount: "0",
    total_amount: "12.5",
    provisional: true,
  });

  // Written fifteen months earlier, the revision prices a month older than the
  // retained ingress and storage history: its metered charges and total are
  // unknown, never zero, and without proven storage hours it is never final.
  server.projectUsage();
  server.backdateUsagePricing(tenant, 15);
  const old = await usage.read(month(-14));
  expect(old.retained_from > old.from).toBe(true);
  expect(old.estimate).toEqual({
    pricing_revision: scheduled.revision,
    currency: "USD",
    base_amount: "12.5",
    ingress_amount: null,
    storage_amount: null,
    total_amount: null,
    provisional: true,
  });
  expect((await usage.read(hours(2))).estimate).toBeNull();
});

test("an administrator reads and replaces the tenant's own resource rules", async ({ server }) => {
  const tenant = server.seedTenant("usage-policy");
  const token = await WyrdClient.connect({
    credential: server.bootstrapServiceInTenant(tenant, ["admin"], "usage-policy-admin"),
  }).accessToken();
  const call = (method: string, path: string, body?: unknown) =>
    fetch(`${server.baseUrl}/v1/tenants/usage-policy${path}`, {
      method,
      headers: { "x-wyrd-access-token": `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  const read = async (): Promise<CardTypes.TenantPolicyRevision> => {
    const response = await call("GET", "/tenant/policy");
    expect(response.status).toBe(200);
    return (await response.json()) as CardTypes.TenantPolicyRevision;
  };

  const initial = await read();
  expect(initial.tenant_id).toBe(tenant);
  expect(initial.document.schema_version).toBe("1");
  expect(initial.document.spec.resources.object_storage ?? null).toBeNull();

  const write: CardTypes.PutTenantResourcesRequest = {
    expected_revision: initial.revision,
    resources: {
      object_storage: { bytes: 1_000_000, on_exhaustion: "reject" },
      bifrost_ingress: { period: "calendar_month_utc", bytes: 5_000_000 },
      member_limit: 5,
    },
  };
  const written = await call("PUT", "/tenant/policy/resources", write);
  expect(written.status).toBe(200);
  const replaced = (await written.json()) as CardTypes.TenantResourcesRevision;
  expect(replaced.revision).not.toBe(initial.revision);
  expect(replaced.resources).toMatchObject({
    object_storage: { bytes: 1_000_000, on_exhaustion: "reject" },
    bifrost_ingress: { period: "calendar_month_utc", bytes: 5_000_000, on_exhaustion: "allow_and_report" },
    member_limit: 5,
  });

  const current = await read();
  expect(current.revision).toBe(replaced.revision);
  expect(current.document.spec.resources).toMatchObject(replaced.resources);

  const stale = await call("PUT", "/tenant/policy/resources", write);
  expect(stale.status).toBe(409);
  expect(await stale.json()).toMatchObject({ code: "WYRD_SPEC_409_CONFLICT" });
  const malformed = await call("PUT", "/tenant/policy/resources", {
    expected_revision: replaced.revision,
    resources: { object_storage: { bytes: 0 } },
  });
  expect(malformed.status).toBe(400);
  expect(await malformed.json()).toMatchObject({ code: "WYRD_SPEC_400_VALIDATION" });
  expect((await read()).revision).toBe(replaced.revision);
});
