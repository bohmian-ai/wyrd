// A tenant administrator reads the tenant's accepted ingress from TypeScript.
import { expect, vi } from "vitest";

import { Usage, type UsageQuery, WyrdClient } from "wyrd-ai";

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
    "object_content",
    "other_managed",
  ]);
  expect(report.total_bytes).toBe(report.totals.reduce((sum, total) => sum + total.bytes, 0));
  expect(report.storage.stored_bytes).toBeGreaterThanOrEqual(0);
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
