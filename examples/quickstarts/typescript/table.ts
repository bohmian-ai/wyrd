import { setTimeout } from "node:timers/promises";
import { Bifrost, TableConfig } from "wyrd-ai";
import { z } from "zod";

// 1. Create a table
const Ticket = z.object({ ticket_id: z.string(), resolved: z.boolean() });
const table = TableConfig.fromJsonSchema("bifrost.datasets.demo_tickets", Ticket);
const db = await Bifrost.connect({ table });
console.log(await db.register());

// 2. Write one row
const ticket = { ticket_id: `T-${crypto.randomUUID()}`, resolved: true };
db.insert(ticket);
await db.flush();

// 3. Read it back
const query =
  "SELECT ticket_id, resolved FROM bifrost.datasets.demo_tickets WHERE ticket_id = $1";
let rows = await db.sql(query, [ticket.ticket_id], Ticket);
for (let retry = 0; rows.length === 0 && retry < 30; retry++) {
  await setTimeout(1000);
  rows = await db.sql(query, [ticket.ticket_id], Ticket);
}
await db.shutdown();
if (rows.length === 0) throw new Error(`${ticket.ticket_id} is not visible yet`);
console.log(rows);
