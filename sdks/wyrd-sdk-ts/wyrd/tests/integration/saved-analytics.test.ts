import { expect, vi } from "vitest";

import { Analytics, type AnalyticsDefinition, WyrdClient } from "wyrd-ai";

import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

/** One aggregate read of a built-in table returning columns `t` and `n`. */
const SQL = "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations";

/** A query binding `$1` to the integer variable `n`, defaulting to 7. */
function query(sql: string): AnalyticsDefinition {
  return {
    kind: "query",
    spec: { sql, parameters: [{ binding: "variable", name: "n", value_type: "integer", default: 7 }] },
  };
}

const test = serverTest();

test("engineer saves, shares and runs a dashboard", async ({ server }) => {
  const author = await Analytics.connect({
    client: WyrdClient.connect({ credential: server.bootstrapService(["editor"], "ts-sa-author") }),
  });
  const teammate = await Analytics.connect({
    client: WyrdClient.connect({ credential: server.bootstrapService(["viewer"], "ts-sa-teammate") }),
  });
  const teammateId = (await teammate.create({ title: "scratch", definition: query(SQL) })).summary.created_by;

  const saved = await author.create({ title: "requests", definition: query(SQL) });
  const queryId = saved.summary.id;
  const chart = await author.create({
    title: "requests chart",
    definition: {
      kind: "chart",
      spec: {
        visualization: { type: "timeseries", x: "t", y: ["n"] },
        query: { saved: { id: queryId, revision: 1 } },
      },
    },
  });
  const board = await author.create({
    title: "overview",
    definition: {
      kind: "dashboard",
      spec: {
        default_range: { last: "6h" },
        variables: [],
        panels: [
          {
            id: "requests",
            layout: { x: 0, y: 0, w: 6, h: 4 },
            chart: { saved: { id: chart.summary.id, revision: 1 } },
          },
        ],
      },
    },
  });
  const boardId = board.summary.id;

  expect(
    (await author.update(queryId, { base_revision: 1, title: "v2", definition: query(`${SQL} + 1`) })).revision,
  ).toBe(2);
  await expect(
    author.update(queryId, { base_revision: 1, title: "lost", definition: query(SQL) }),
  ).rejects.toMatchObject({
    code: "WYRD_ANALYTICS_409_REVISION_CONFLICT",
  });
  expect((await author.revision(queryId, 1)).title).toBe("requests");
  expect((await author.revisions(queryId)).revisions).toHaveLength(2);
  expect((await author.list()).assets.map((asset) => asset.id)).toEqual(expect.arrayContaining([queryId, boardId]));

  await expect(teammate.get(boardId)).rejects.toMatchObject({ code: "WYRD_ANALYTICS_404_ASSET_NOT_FOUND" });
  const subject = { principal: { id: teammateId, kind: "service" } } as const;
  await expect(author.grant(boardId, { subject, level: "read", include_dependencies: false })).rejects.toMatchObject({
    code: "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY",
  });
  const access = await author.grant(boardId, { subject, level: "read", include_dependencies: true });

  expect((await teammate.get(boardId)).summary.access).toEqual({ read: true, edit: false, manage: false });
  const ran = await teammate.executeDashboard(boardId, { selections: { variables: {} } });
  expect(ran.panels[0]?.outcome.state).toBe("populated");
  const opened = (await teammate.get(boardId)).definition;
  if (opened.kind !== "dashboard") throw new Error("a dashboard reopens as a dashboard");
  const unsaved = await teammate.executeDashboardDefinition({ definition: opened.spec });
  expect(unsaved.dashboard).toBeUndefined();
  expect(unsaved.panels[0]?.outcome).toMatchObject({ state: "populated" });
  expect(unsaved.panels[0]?.executed).toEqual(ran.panels[0]?.executed);
  const one = await author.execute({ target: { asset: { id: chart.summary.id, revision: 1 } } });
  expect(one.outcome.state).toBe("populated");

  expect(await teammate.home()).toEqual({ dashboard: null });
  await teammate.selectHome(boardId);
  expect((await teammate.home()).dashboard?.summary.id).toBe(boardId);
  expect(await author.home()).toEqual({ dashboard: null });

  await author.revoke(boardId, access.grants[0]?.binding_id ?? "");
  await expect(teammate.get(boardId)).rejects.toMatchObject({ code: "WYRD_ANALYTICS_404_ASSET_NOT_FOUND" });
  await expect(teammate.home()).rejects.toMatchObject({ code: "WYRD_ANALYTICS_404_ASSET_NOT_FOUND" });
  await teammate.resetHome();
  expect(await teammate.home()).toEqual({ dashboard: null });
});
