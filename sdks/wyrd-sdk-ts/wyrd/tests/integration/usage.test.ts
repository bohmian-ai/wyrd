// A tenant administrator reads the tenant's accepted ingress from TypeScript.
import { expect, vi } from "vitest";
import { z } from "zod";

import { Bifrost, TableConfig, Usage, type UsageQuery, WyrdClient } from "wyrd-ai";

import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

const test = serverTest();

/** An hourly query over the `span` hours ending now. */
function hours(span: number): UsageQuery {
  const now = Date.now();
  return { from: new Date(now - span * 3_600_000).toISOString(), to: new Date(now).toISOString(), granularity: "hour" };
}

test("an administrator reads a provisional report of every source", async ({ server: _ }) => {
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
