import { expect, test } from "vitest";

import { run } from "../profile/verification-driver.mjs";

test.each([2_000, 4_000])("a window paced at %i per second sends every slot of that rate", async (rate) => {
  const result = { execution_id: "execution", outcome: { verdict: "passed", requirements: [] } };
  const state = { run: () => ({ observe: { verify: async () => result } }) };
  const configuration = { verifier: "bench-single-assert", arrivals: [{}, {}] };

  const { calls } = await run(configuration, Array(4).fill(state), 4, 0.1, rate);

  const due = calls.map((call: { due_ns: number }) => call.due_ns).sort((a: number, b: number) => a - b);
  expect(due).toEqual(Array.from({ length: rate / 10 }, (_, slot) => Math.round((slot * 1e9) / rate)));
});
