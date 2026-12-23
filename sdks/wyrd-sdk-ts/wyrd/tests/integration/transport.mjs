/** Standalone process for the public transport journey, without serverTest's gRPC override. */
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { z } from "zod";
import { Bifrost, TableConfig } from "wyrd-ai";

const table = `bifrost.datasets.ts_${randomUUID().replaceAll("-", "")}`;
const schema = z.object({ value: z.int() });
const client = await Bifrost.connect({ table: TableConfig.fromJsonSchema(table, schema) });
try {
  assert.equal(await client.register(), "created");
  client.insert({ value: 91 });
  await client.flush();
  assert.deepEqual(await client.sql(`SELECT value FROM ${table}`, [], z.object({ value: z.bigint() })), [
    { value: 91n },
  ]);
} finally {
  await client.shutdown();
}
