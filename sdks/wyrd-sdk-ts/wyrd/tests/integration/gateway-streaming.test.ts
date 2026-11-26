// TypeScript's own surface: the OpenAI Node client's async stream relayed
// through the Gateway. Not one of the shared stories in `fixtures/README.md`.
import OpenAI from "openai";
import { expect, vi } from "vitest";

import { Gateway, WyrdClient } from "wyrd-ai";
import { cli } from "@wyrd/testing";

import { serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

vi.stubEnv("WYRD_TEST_GATEWAY_PROVIDER_KEY", "sk-native-upstream");

/** The answer `hi` as Chat Completions Server-Sent Events, ending with `[DONE]`. */
const STREAMED = [
  { choices: [{ index: 0, delta: { role: "assistant", content: "h" } }] },
  { choices: [{ index: 0, delta: { content: "i" }, finish_reason: "stop" }] },
]
  .map((chunk) => ({ id: "chatcmpl-2", object: "chat.completion.chunk", created: 1, model: "gpt-4o", ...chunk }))
  .map((chunk) => `data: ${JSON.stringify(chunk)}\n\n`)
  .join("")
  .concat("data: [DONE]\n\n");

/** A server whose `openai` deployment of `gpt-4o` streams from the local upstream. */
const test = serverTest({
  provider: () => ({ status: 200, body: STREAMED, contentType: "text/event-stream" }),
}).extend<{ gpt4o: void }>({
  gpt4o: [
    async ({ server: _ }, use) => {
      await cli.putProviderCredential({
        name: "openai-key",
        provider: "openai",
        source: { environment: { binding: "test-provider-key" } },
      });
      await (await Gateway.connect()).putDeployment({
        name: "openai",
        adapter: "openai",
        auth: { bearer: { credential: "openai-key" } },
        capabilities: ["chat_completions"],
      });
      await use();
    },
    { scope: "file" },
  ],
});

test("streamed answer relays through the gateway", async ({ gpt4o: _ }) => {
  const caller = WyrdClient.connect();
  const client = new OpenAI({ baseURL: `${caller.serverUrl}/v1`, apiKey: await caller.accessToken() });

  const deltas = [];
  for await (const chunk of await client.chat.completions.create({
    model: "openai/gpt-4o",
    max_completion_tokens: 16,
    messages: [{ role: "user", content: "hi" }],
    stream: true,
  })) {
    deltas.push(chunk.choices[0]?.delta.content);
  }

  // `join` writes a missing delta as nothing.
  expect(deltas.join("")).toBe("hi");
});

test("status counts the streamed call's metadata row and reports no quota", async ({ gpt4o: _ }) => {
  const gateway = await Gateway.connect();
  const before = (await gateway.status()).recording.staged;
  const caller = WyrdClient.connect();
  const client = new OpenAI({ baseURL: `${caller.serverUrl}/v1`, apiKey: await caller.accessToken() });
  for await (const _chunk of await client.chat.completions.create({
    model: "openai/gpt-4o",
    messages: [{ role: "user", content: "hi" }],
    stream: true,
  })) {
    // Read the stream to its end.
  }

  // The row is staged once the relay ends, after the client reads `[DONE]`.
  await expect.poll(async () => (await gateway.status()).recording.staged).toBeGreaterThan(before);
  const status = await gateway.status();
  expect(status.recording.dropped).toBe(0);
  expect(status.quotas).toEqual([]);
  expect(status.catalog).toMatchObject({ source: "genai-prices", state: "unavailable", revision: null });
});
