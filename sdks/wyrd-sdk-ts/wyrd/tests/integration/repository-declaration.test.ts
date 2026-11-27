// A tenant declares its connected repository's review policy from `wyrd.toml`
// or a Repository Card: Wyrd verifies the repository against the GitHub
// connection, registers only the listed Verifiers, and selects the declared
// version only once the declaration completes.
import { copyFileSync, cpSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { expect, vi } from "vitest";

import {
  type CardRef,
  Cards,
  GithubConnection,
  type ListRepositoriesResponse,
  type RepositoryStatus,
  WyrdClient,
  verify,
} from "wyrd-ai";
import { cli, signInGithubBrowser } from "@wyrd/testing";

import { fixture, serverTest } from "../support/server.js";

vi.setConfig({ testTimeout: 60_000 });

/** A fresh deployment per test whose tenant connected installation `101` with `acme/api` and `acme/web`. */
const test = serverTest({ githubApp: true, perTest: true }).extend<{
  admin: WyrdClient;
  cards: Cards;
}>({
  admin: async ({ server }, use) => {
    const github = server.githubApp;
    github.addInstallation(101, [
      { id: 1, fullName: "acme/api" },
      { id: 2, fullName: "acme/web" },
    ]);
    github.addUser("octo", [101]);
    github.signIn("octo");
    github.installTarget(101);
    const key = server.bootstrapService(["admin"], "repository_admin");
    const admin = WyrdClient.connect({ credential: key });
    const receipt = await (await GithubConnection.connect({ client: admin })).begin();
    expect(signInGithubBrowser(server.baseUrl, server.tenantSlug, key).open(receipt.authorization_url).status).toBe(
      200,
    );
    await use(admin);
  },
  cards: async ({ admin }, use) => use(await Cards.connect({ client: admin })),
});

/** A copy of the story fixtures whose origin is `fullName` on the mock's host. */
function checkout(host: string, fullName: string): string {
  const root = mkdtempSync(join(tmpdir(), "wyrd-ts-checkout-"));
  cpSync(fixture("cards/repository_declaration"), root, { recursive: true });
  mkdirSync(join(root, ".git"));
  writeFileSync(join(root, ".git/config"), `[remote "origin"]\n\turl = http://${host}/${fullName}.git\n`);
  return root;
}

/** Make `policies/<variant>.toml` the checkout's `wyrd.toml` and return its path. */
function policy(root: string, variant: string): string {
  const toml = join(root, "wyrd.toml");
  copyFileSync(join(root, "policies", `${variant}.toml`), toml);
  return toml;
}

/** The served Repository selection and binding count of `ref`. */
async function repository(cards: Cards, ref: CardRef): Promise<[RepositoryStatus | null | undefined, number]> {
  const status = (await cards.get(ref)).status;
  return [status?.repository, status?.verification?.binding_ids?.length ?? 0];
}

test("toml policy is selected only once declared", async ({ server, cards, admin }) => {
  await cards.declareFromPath(fixture("cards/verify_in_real_time/answer-check.yaml"));
  const root = checkout(server.githubApp.host, "acme/api");

  const first = await cards.declareFromPath(policy(root, "minimal"));
  expect(first.root).toMatchObject({ kind: "Repository", name: "api" });
  expect(first.outcomes.map((outcome) => outcome.card_ref.name)).toEqual(["code-review", "api"]);
  expect(await repository(cards, first.root)).toEqual([
    { selected: true, selected_version: first.root.version, selected_bindings: 1, full_name: "acme/api" },
    1,
  ]);
  expect((await cards.declareFromPath(policy(root, "minimal"))).root).toEqual(first.root);

  const changed = await cards.declareFromPath(policy(root, "changed"));
  expect(changed.root.version).not.toBe(first.root.version);
  expect(await repository(cards, changed.root)).toEqual([
    { selected: true, selected_version: changed.root.version, selected_bindings: 2, full_name: "acme/api" },
    2,
  ]);
  // The replaced version names the selected version's bindings without another read.
  expect((await repository(cards, first.root))[0]).toMatchObject({
    selected: false,
    selected_version: changed.root.version,
    selected_bindings: 2,
  });

  await expect(cards.declareFromPath(policy(root, "pinned"))).rejects.toMatchObject({
    code: "WYRD_REGISTRY_409_SPEC_DRIFT",
  });
  await expect(cards.declareFromPath(policy(root, "missing"))).rejects.toMatchObject({
    code: "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY",
  });
  expect((await repository(cards, changed.root))[0]?.selected).toBe(true);

  expect((await cards.declareFromPath(policy(root, "rollback"))).root).toEqual(first.root);
  expect((await repository(cards, first.root))[0]?.selected).toBe(true);

  const empty = await cards.declareFromPath(policy(root, "empty"));
  expect(await repository(cards, empty.root)).toEqual([
    { selected: true, selected_version: empty.root.version, selected_bindings: 0, full_name: "acme/api" },
    0,
  ]);
  expect((await (await GithubConnection.connect({ client: admin })).get()).state).toBe("active");
});

test("yaml repository declares through the same lifecycle", async ({ cards }) => {
  const receipt = await cards.declareFromPath(fixture("cards/repository_declaration/repository.yaml"));
  expect(receipt.root).toMatchObject({ kind: "Repository", name: "web" });
  const [status, bindings] = await repository(cards, receipt.root);
  expect([status?.selected, status?.full_name, bindings]).toEqual([true, "acme/web", 1]);
});

test("the repository listing joins selection, access and bindings", async ({ server, cards }) => {
  const receipt = await cards.declareFromPath(fixture("cards/repository_declaration/repository.yaml"));
  const rows = (page: ListRepositoriesResponse): unknown[] =>
    page.items.map((row) => [row.name ?? null, row.full_name ?? null, row.readiness]);
  const web = ["web", "acme/web", "ready"];
  const api = [null, "acme/api", "undeclared"];

  const listed = await cards.repositories();
  expect(rows(listed)).toEqual([web, api]);
  expect([listed.total, listed.undeclared_included, listed.next_cursor ?? null]).toEqual([2, true, null]);
  expect(listed.items[0]).toMatchObject({
    selected_version: receipt.root.version,
    versions: 1,
    bindings: 1,
    repository_id: "2",
  });
  const first = await cards.repositories({ limit: 1 });
  const rest = await cards.repositories({ limit: 1, cursor: first.next_cursor });
  expect([rows(first), rows(rest), rest.total]).toEqual([[web], [api], 2]);
  expect(rows(await cards.repositories({ repository_id: "2" }))).toEqual([web]);
  expect(rows(await cards.repositories({ show: "undeclared" }))).toEqual([api]);

  const reader = await Cards.connect({
    client: WyrdClient.connect({ credential: server.scopedApiKey("repositories_cards_only", ["cards:read"]) }),
  });
  const hidden = await reader.repositories();
  expect([rows(hidden), hidden.undeclared_included]).toEqual([[web], false]);
  await expect(cards.repositories({ limit: 0 })).rejects.toMatchObject({
    code: "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE",
  });
  await expect(cards.repositories({ cursor: "not-a-cursor" })).rejects.toMatchObject({
    code: "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
  });
  const none = await Cards.connect({
    client: WyrdClient.connect({ credential: server.scopedApiKey("repositories_no_cards", ["executions:read"]) }),
  });
  await expect(none.repositories()).rejects.toMatchObject({ code: "WYRD_PERMISSION_403_DENIED_RBAC" });
});

test("repository identity is verified by the connection", async ({ server, cards }) => {
  await expect(
    cards.declareFromPath(policy(checkout(server.githubApp.host, "acme/vault"), "minimal")),
  ).rejects.toMatchObject({ code: "WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE" });

  const root = checkout(server.githubApp.host, "acme/api");
  await cards.declareFromPath(policy(root, "minimal"));
  await expect(cards.declareFromPath(policy(root, "named"))).rejects.toMatchObject({
    code: "WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT",
  });
});

test("cli checks offline and declares the policy", async ({ server, cards, admin }) => {
  const root = checkout(server.githubApp.host, "acme/api");

  const report = cli.declareCheck(policy(root, "minimal"));
  expect(report.cards.map((card) => card.name)).toEqual(["code-review", "api"]);
  expect(report.deferred).toEqual([
    "repository_identity",
    "registered_references",
    "authorization",
    "version_assignment",
  ]);
  const bare = mkdtempSync(join(tmpdir(), "wyrd-ts-bare-"));
  cpSync(fixture("cards/repository_declaration"), bare, { recursive: true });
  expect(() => cli.declareCheck(policy(bare, "minimal"))).toThrow(
    expect.objectContaining({
      code: "WYRD_LOADER_400_INVALID_ENVELOPE",
      details: { diagnostics: [expect.objectContaining({ code: "WYRD_REGISTRY_400_REPOSITORY_IDENTITY_MISSING" })] },
    }),
  );
  await expect(cli.declare(policy(root, "broken"))).rejects.toMatchObject({
    code: "WYRD_LOADER_400_INVALID_ENVELOPE",
  });

  const receipt = await cli.declare(policy(root, "minimal"), { client: admin });
  expect(receipt.root.kind).toBe("Repository");
  expect((await repository(cards, receipt.root))[0]?.selected).toBe(true);
});

test("pull requests admit pinned executions and supersede them", async ({ server, cards }) => {
  const github = server.githubApp;
  const receipt = await cards.declareFromPath(policy(checkout(github.host, "acme/api"), "minimal"));
  const [binding] = (await cards.get(receipt.root)).status?.verification?.binding_ids ?? [];
  const token = await WyrdClient.connect().accessToken();
  const deliver = async (action: string) => {
    expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, action)).toBe(202);
    const response = await fetch(`${server.baseUrl}/v1/verification/bindings/${binding}`, {
      headers: { "x-wyrd-access-token": `Bearer ${token}` },
    });
    const { last_execution_id: latest } = (await response.json()) as { last_execution_id: string };
    return (await verify.Execution.connect(latest)).status();
  };
  const inspect = async (id: string) => (await verify.Execution.connect(id)).status();

  github.setPullRequest(1, 7, "b1", "a1");
  const opened = await deliver("opened");
  expect(opened.status).toBe("pending");
  expect(opened.pull_request).toMatchObject({
    number: 7,
    repository_id: "1",
    base: { ref: "main", sha: "b1" },
    head: { ref: "feature", sha: "a1" },
    head_repository_id: "1",
  });
  expect(opened.pull_request?.delivery_id).toBeTruthy();

  github.setPullRequest(1, 7, "b1", "b2");
  const pushed = await deliver("synchronize");
  expect(pushed.execution_id).not.toBe(opened.execution_id);
  const superseded = await inspect(opened.execution_id);
  expect([superseded.status, superseded.error?.code, superseded.pull_request?.head.sha]).toEqual([
    "cancelled",
    "pull_request_superseded",
    "a1",
  ]);

  github.setPullRequest(1, 7, "b1", "b2", false, false);
  expect(github.deliverPullRequest(server.baseUrl, 101, 1, 7, "closed")).toBe(202);
  const closed = await inspect(pushed.execution_id);
  expect([closed.status, closed.error?.code]).toEqual(["cancelled", "pull_request_closed"]);
});

test("a review request admits a new generation and replays by key", async ({ server, cards, admin }) => {
  const github = server.githubApp;
  await cards.declareFromPath(policy(checkout(github.host, "acme/api"), "minimal"));
  const connection = await GithubConnection.connect({ client: admin });
  const review = (key: string, number = 8) =>
    connection.reviewPullRequest({ host: github.host, repository_id: "1", number }, key);
  const inspect = async (id: string) => (await verify.Execution.connect(id, { client: admin })).status();
  github.setPullRequest(1, 8, "b1", "a1");

  const first = await review("ts-review-a");
  const [member] = first.executions;
  expect((await inspect(member)).pull_request).toMatchObject({
    generation: first.generation,
    members: [member],
    request_key: "ts-review-a",
  });
  expect(await review("ts-review-a")).toEqual(first);

  const second = await review("ts-review-b");
  expect(second.generation).not.toBe(first.generation);
  const superseded = await inspect(member);
  expect([superseded.status, superseded.error?.code]).toEqual(["cancelled", "pull_request_superseded"]);
  expect(await review("ts-review-a")).toEqual(first);

  github.setPullRequest(1, 9, "b1", "a1", false, false);
  await expect(review("ts-review-closed", 9)).rejects.toMatchObject({
    code: "WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE",
    details: { reason: "closed" },
  });
});
