import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { Cards, type CardRef, type ProtectedExecutionResult, WyrdClient, WyrdError } from "wyrd-ai";

/** Input supplied by the isolated PostgreSQL fixture over stdin. */
interface ProtectedFixture {
  readonly origin: string;
  readonly token: string;
  readonly verifier: CardRef;
  readonly rule: CardRef;
  readonly set: CardRef;
  readonly projection: ProtectedExecutionResult;
}

/** Check the public SDK projection and the refusal of private inspection. */
async function testProtectedDisclosure(): Promise<void> {
  const fixture = JSON.parse(readFileSync(0, "utf8")) as ProtectedFixture;
  const cards = await Cards.connect({
    client: WyrdClient.connect({ serverUrl: fixture.origin, credential: fixture.token }),
  });
  const result = await cards.protectedResult(fixture.projection.execution_id);
  assert.deepEqual(result, fixture.projection);
  assert.ok(!JSON.stringify(result).includes("PRIVATE_"));

  const manifest = await cards.resolveRequirements({
    requirement_sets: [fixture.set],
    requirements: [fixture.rule],
  });
  assert.equal(manifest.requirements.length, 1);
  assert.deepEqual(manifest.requirements[0]?.ref, fixture.rule);
  assert.deepEqual(manifest.requirements[0]?.set_refs, [fixture.set]);
  assert.equal(manifest.requirements[0]?.direct, true);

  await assert.rejects(
    cards.inspectProtected(fixture.verifier),
    (error: unknown) => error instanceof WyrdError && error.status === 403 && !error.message.includes("PRIVATE_"),
  );
}

await testProtectedDisclosure();
