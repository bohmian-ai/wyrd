// A tenant administrator discovers a Service account and grants it Roles.
// A new Service account holds direct `workload`: it queries but cannot author
// until `editor` is granted, and each change reaches the key's next token.
// One stable runtime account runs every release of its Service family.
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { expect, vi } from "vitest";
import { z } from "zod";

import { Bifrost, Cards, Principals, WyrdClient, WyrdState } from "wyrd-ai";
import type {
  CardLookupResponse,
  RelatedCardsResponse,
  AccessOperation,
  AccessSummary,
  CreateRoleBindingRequest,
  PermissionScope,
  PrincipalKind,
  PrincipalSummary,
} from "wyrd-ai";

import { observedServiceTest as test } from "../support/observed-service.js";
import { declared, fixture, runtimeAccount } from "../support/server.js";

vi.setConfig({ testTimeout: 120_000 });

/** A tenant-wide query over a built-in table, which `workload` permits. */
const TENANT_WIDE = "SELECT COUNT(*) AS n FROM bifrost.drift.observations";

/** A Card only an author can register. */
const AUTHORED = fixture("cards/gateway_inference/ask-prompt.yaml");

/** The one operation the custom roles in these tests carry. */
const READS: AccessOperation[] = [{ resource: "cards", action: "read" }];

const DENIED = { code: "WYRD_PERMISSION_403_DENIED_RBAC" };

const ROOT_REFUSED = { code: "WYRD_AUTH_401_WORKLOAD_UID_REFUSED" };

const KEY_REFUSED = { code: "WYRD_AUTH_401_API_KEY_INVALID" };

/** Create the unrestricted Service account `name` holding only `workload`; its principal id and key. */
async function issue(name: string): Promise<{ principal: string; key: string }> {
  const created = await (await Principals.connect()).createServicePrincipal({
    name,
    assignments: [{ role: "workload", scope: "all" }],
  });
  return { principal: created.principal_id, key: created.credential };
}

/** A request binding `role` tenant-wide to one account. */
function bindAll(id: string, kind: PrincipalKind, role: string): CreateRoleBindingRequest {
  return { subject: { principal: { id, kind } }, role, scope: "all" };
}

/** Each grant's role and source kind, in role, then source order; the summary promises no order. */
function grants(access: AccessSummary): [string, string][] {
  return access.grants
    .map((grant): [string, string] => [grant.role, grant.source.kind])
    .sort(([role, source], [otherRole, otherSource]) =>
      role === otherRole ? source.localeCompare(otherSource) : role.localeCompare(otherRole),
    );
}

/** Register `AUTHORED` through a fresh client, so it carries the key's next token. */
async function author(key: string): Promise<unknown> {
  return (await Cards.connect({ client: WyrdClient.connect({ credential: key }) })).declareFromPath(AUTHORED);
}

test("bound editor reaches the next request until unbound", async ({ bundle: _ }) => {
  const { principal, key } = await issue("granted-editor");
  const principals = await Principals.connect();

  const [found] = (await principals.list({ kind: "service", name: "granted-editor" })).principals;
  expect(found?.principal_id).toBe(principal);
  expect(found?.workload_restriction).toEqual({ mode: "unrestricted" });
  expect(grants(await principals.access(principal))).toEqual([["workload", "direct"]]);
  const reader = await Bifrost.connect({ client: WyrdClient.connect({ credential: key }) });
  expect((await reader.sql(TENANT_WIDE)).numRows).toBe(1);
  await reader.shutdown();
  await expect(author(key)).rejects.toMatchObject(DENIED);

  const granted = await principals.bind(bindAll(principal, "service", "editor"));
  expect(granted.scope).toBe("all");
  expect((await principals.bind(bindAll(principal, "service", "editor"))).id).toBe(granted.id);
  expect(grants(await principals.access(principal))).toEqual([
    ["editor", "direct"],
    ["workload", "direct"],
  ]);
  await author(key);

  await principals.unbind(granted.id);
  expect(grants(await principals.access(principal))).toEqual([["workload", "direct"]]);
  await expect(author(key)).rejects.toMatchObject(DENIED);
});

test("only a tenant admin assigns roles", async ({ bundle: _ }) => {
  const { principal, key } = await issue("own-roles");
  const [workload] = (await (await Principals.connect()).access(principal)).grants;
  const own = await Principals.connect({ client: WyrdClient.connect({ credential: key }) });

  await expect(own.bind(bindAll(principal, "service", "editor"))).rejects.toMatchObject(DENIED);
  await expect(own.unbind(workload?.binding_id ?? "")).rejects.toMatchObject(DENIED);
});

test("direct and idp user assignments coexist", async ({ server }) => {
  const user = server.bootstrapUser(["viewer"], "pr-person");
  const principals = await Principals.connect();

  const page = await principals.list({ email: "pr-person@test.wyrd" });
  expect(page.principals.map((found) => [found.principal_id, found.kind])).toEqual([[user, "user"]]);
  expect(page.next).toBeNull();
  expect(page.principals[0]?.workload_restriction).toBeNull();

  const granted = await principals.bind(bindAll(user, "user", "viewer"));
  expect(grants(await principals.access(user))).toEqual([
    ["viewer", "direct"],
    ["viewer", "provider"],
  ]);
  await principals.unbind(granted.id);
  expect(grants(await principals.access(user))).toEqual([["viewer", "provider"]]);
});

test("a role filter pages this tenants holders with their counts", async ({ server }) => {
  const principals = await Principals.connect();
  await principals.putRole("ledger_reader", { operations: READS });
  const users = new Set(["ann", "bo"].map((name) => server.bootstrapUser(["ledger_reader"], name)));
  const service = await issue("ledger-service");
  await principals.bind(bindAll(service.principal, "service", "ledger_reader"));
  // Another tenant's holder of a same-named role is never counted or listed.
  const other = server.seedTenant("ledger-other");
  const foreign = await Principals.connect({
    client: WyrdClient.connect({ credential: server.bootstrapServiceInTenant(other, ["admin"], "other-admin") }),
  });
  await foreign.putRole("ledger_reader", { operations: READS });
  await foreign.createServicePrincipal({ name: "stranger", assignments: [{ role: "ledger_reader", scope: "all" }] });

  const seen: PrincipalSummary[] = [];
  let after: string | null = null;
  do {
    const page = await principals.list({ role: "ledger_reader", limit: 1, after });
    expect(page.counts).toEqual({ active: 3, suspended: 0 });
    seen.push(...page.principals);
    after = page.next ?? null;
  } while (after);

  const byId = new Map(seen.map((found) => [found.principal_id, found]));
  expect(new Set(byId.keys())).toEqual(new Set([...users, service.principal]));
  expect(byId.get(service.principal)).toMatchObject({
    authentication: null,
    roles: [
      { role: "ledger_reader", scope: "all" },
      { role: "workload", scope: "all" },
    ],
  });
  for (const user of users) {
    expect(byId.get(user)).toMatchObject({
      authentication: "sso",
      display_name: null,
      roles: [{ role: "ledger_reader", scope: "all" }],
    });
  }
});

test("a role name outside the role-name rule is refused wherever a role is created", async ({ server }) => {
  // Role names are lowercase letters, digits and underscores; a hyphen is refused with its stable code, and nothing is stored.
  const principals = await Principals.connect();
  await expect(principals.putRole("ledger-reader", { operations: READS })).rejects.toMatchObject({
    code: "WYRD_SPEC_400_VALIDATION",
  });
  expect((await principals.list({ role: "ledger-reader" })).principals).toEqual([]);
  // The harness seeds roles through the same rule, so it can never store one that API-key sign-in then reads as corrupt.
  expect(() => server.scopedApiKey("ledger-reader", ["cards:read"])).toThrow(/role name must match/);
  const key = server.scopedApiKey("ledger_reader_seeded", ["cards:read"]);
  expect(await WyrdClient.connect({ credential: key }).accessToken()).toEqual(expect.any(String));
});

test("a role nobody holds lists no one", async () => {
  const nobody = await (await Principals.connect()).list({ role: "no_such_role" });
  expect(nobody.principals).toEqual([]);
  expect(nobody.counts).toEqual({ active: 0, suspended: 0 });
});

test("roles carry their description and member count", async ({ server }) => {
  const principals = await Principals.connect();
  const created = await principals.putRole("summary_reader", { operations: READS, description: "Reads ledger Cards" });
  expect(created).toMatchObject({ description: "Reads ledger Cards", member_count: 0 });

  server.bootstrapUser(["summary_reader"], "summary-holder");
  const roles = new Map((await principals.roles()).roles.map((role) => [role.name, role]));
  expect(roles.get("summary_reader")?.member_count).toBe(1);
  expect(roles.get("viewer")?.description).toBe("Read Cards, executions, artifacts and tables");

  // The role is replaced whole: a request without a description clears it.
  const cleared = await principals.putRole("summary_reader", { operations: READS });
  expect(cleared).toMatchObject({ description: null, member_count: 1 });
});

test("a built in role refuses a new description", async () => {
  await expect(
    (await Principals.connect()).putRole("viewer", { operations: READS, description: "Mine now" }),
  ).rejects.toMatchObject({ code: "WYRD_SPEC_400_VALIDATION" });
});

test("roles page by name prefix and resolve beyond the first page", async () => {
  const principals = await Principals.connect();
  const names = Array.from({ length: 55 }, (_, index) => `zz_page_${String(index).padStart(2, "0")}`);
  for (const name of names) {
    await principals.putRole(name, { operations: READS });
  }

  const first = await principals.roles({ q: "ZZ_PAGE_" });
  expect(first.roles).toHaveLength(50);
  const after = first.next_cursor ?? undefined;
  expect(after).toBeDefined();
  const rest = await principals.roles({ q: "zz_page_", after });
  expect([...first.roles, ...rest.roles].map((role) => role.name)).toEqual(names);
  expect(rest.next_cursor).toBeNull();

  await expect(principals.roles({ q: "zz_", after })).rejects.toMatchObject({ code: "WYRD_SPEC_400_VALIDATION" });

  const exact = await principals.roles({ name: "zz_page_54" });
  expect(exact.roles.map((role) => role.name)).toEqual(["zz_page_54"]);
  const edited = await principals.putRole("zz_page_54", {
    operations: READS,
    description: "Edited beyond the first page",
  });
  expect(edited.description).toBe("Edited beyond the first page");
});

test("every grant page carries the complete permissions", async () => {
  const { principal } = await issue("paged-grants");
  const principals = await Principals.connect();
  await principals.putRole("paged_reader", { operations: READS });
  for (let family = 0; family < 50; family += 1) {
    await principals.bind({
      subject: { principal: { id: principal, kind: "service" } },
      role: "paged_reader",
      scope: { card: { family: { kind: "Prompt", name: `ledger-${String(family).padStart(2, "0")}` } } },
    });
  }
  await principals.bind(bindAll(principal, "service", "editor"));

  const page = await principals.access(principal);
  expect(page.grants).toHaveLength(50);
  expect(page.grants.map((grant) => grant.role)).not.toContain("editor");
  const later = await principals.access(principal, { after: page.next_cursor ?? undefined });
  expect(later.next_cursor).toBeNull();
  const editor = later.grants.at(-1);
  expect(editor?.role).toBe("editor");
  expect(later.permissions).toEqual(page.permissions);
  expect(page.permissions).toEqual(expect.arrayContaining([...(editor?.permissions ?? [])]));
});

test("users manage personal keys", async ({ server }) => {
  const ceiling = ["personal_credentials:write", "cards:read", "personal_credentials:read"];
  const [user, key] = server.bootstrapUserKey(["editor"], "keeper", ceiling) as [string, string];
  const own = await Principals.connect({ client: WyrdClient.connect({ credential: key }) });

  const me = await own.me();
  expect(me).toMatchObject({
    principal_id: user,
    principal_kind: "user",
    username: "keeper",
    authentication: "password",
    display_name: null,
    email: null,
  });
  expect(me.permissions).toEqual([...ceiling].sort());

  const page = await own.listCredentialsPage(user, { limit: 10 });
  expect(page.next_cursor).toBeUndefined();
  expect(page.credentials).toHaveLength(1);
  const [listed] = page.credentials;
  expect(listed?.name).toBe("keeper");
  expect(listed?.permission_ceiling).toEqual([...ceiling].sort());
  expect(listed?.expires_at).not.toBeNull();
  await expect(own.listCredentials(user)).rejects.toMatchObject({ code: "WYRD_SPEC_400_VALIDATION" });
  await expect(own.issueCredential(user)).rejects.toMatchObject({ code: "WYRD_SPEC_400_VALIDATION" });

  const expected = new Set([...server.seedUserKeys(user, 105), listed?.id]);
  const seen: string[] = [];
  let cursor: string | undefined;
  do {
    const next = await own.listCredentialsPage(user, { limit: 100, cursor });
    expect(next.credentials.length).toBeLessThanOrEqual(100);
    seen.push(...next.credentials.map((credential) => credential.id));
    cursor = next.next_cursor;
  } while (cursor !== undefined);
  expect(new Set(seen).size).toBe(seen.length);
  expect(new Set(seen)).toEqual(expected);

  const admin = await Principals.connect();
  expect(new Set((await admin.listCredentials(user)).credentials.map((credential) => credential.id))).toEqual(expected);
  await expect(admin.me()).rejects.toMatchObject(DENIED);

  await own.revokeCredential(user, listed?.id ?? "");
  await expect(
    Principals.connect({ client: WyrdClient.connect({ credential: key }) }).then((revoked) => revoked.me()),
  ).rejects.toMatchObject(KEY_REFUSED);
});

/** The second release of the observed Service, sharing its Agent and Model. */
const RELEASE_2 = fixture("cards/observe_a_run/observed-service-2.yaml");

const FAMILY = { mode: "family", kind: "Service", name: "observed-service" } as const;

/** Declare {@link RELEASE_2} and pull it, so a state can run as it. */
async function secondRelease(): Promise<{ bundle: string; uid: string }> {
  const cards = await Cards.connect();
  const receipt = await cards.declareFromPath(RELEASE_2);
  const bundle = mkdtempSync(join(tmpdir(), "wyrd-ts-release-2-"));
  await cards.pull(receipt.root, bundle);
  return { bundle, uid: declared(receipt).uid };
}

test("stable accounts preserve execution identity", async ({ bundle, server, reader }) => {
  const release2 = await secondRelease();
  const account = await runtimeAccount({ kind: "Service", name: "observed-service" });
  expect((await runtimeAccount({ kind: "Service", name: "observed-service" })).principalId).toBe(account.principalId);
  const family = WyrdClient.connect({ credential: account.key });
  const states = [
    WyrdState.fromPath(bundle, { client: family }),
    WyrdState.fromPath(release2.bundle, { client: family }),
  ];
  expect(states[1]?.rootRef.uid).toBe(release2.uid);
  expect(states[0]?.rootRef.uid).not.toBe(release2.uid);

  const runs = await Promise.all(
    states.map(async (state, index) => {
      await state.startBifrost();
      const run = state.run();
      expect(await run.forCard("model").observe.submit("observed-drift", { latency: index + 1 })).toEqual({
        kind: "recorded",
      });
      await state.shutdown();
      return run.runId;
    }),
  );
  server.flushBifrost();

  const rows = await reader.sql(
    "SELECT run_id, subject_card_uid, num_value FROM bifrost.drift.observations WHERE run_id = $1 OR run_id = $2 ORDER BY num_value",
    runs,
    z.object({ run_id: z.string(), subject_card_uid: z.string(), num_value: z.number() }),
  );
  const model = states[0]?.cardRef("model").uid;
  expect(rows).toEqual([
    { run_id: runs[0], subject_card_uid: model, num_value: 1 },
    { run_id: runs[1], subject_card_uid: model, num_value: 2 },
  ]);

  const component = states[0]?.cardRef("agent").uid ?? "";
  await expect(family.forWorkload(component).accessToken()).rejects.toMatchObject(ROOT_REFUSED);
});

test("a tenant admin restricts accounts to one family runtime", async ({ bundle: _ }) => {
  const principals = await Principals.connect();
  const owner = await runtimeAccount({ kind: "Service", name: "observed-service" });
  const { principal, key } = await issue("stable-spare");

  await expect(principals.setWorkloadRestriction(principal, FAMILY)).rejects.toMatchObject({
    code: "WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT",
  });
  const other = { mode: "family", kind: "Service", name: "stable-spare-family" } as const;
  expect((await principals.setWorkloadRestriction(principal, other)).workload_restriction).toEqual(other);
  expect((await principals.setWorkloadRestriction(principal, { mode: "unrestricted" })).workload_restriction).toEqual({
    mode: "unrestricted",
  });
  const own = await Principals.connect({ client: WyrdClient.connect({ credential: owner.key }) });
  await expect(own.setWorkloadRestriction(principal, other)).rejects.toMatchObject(DENIED);

  await principals.revokePrincipal(principal, { principal_kind: "service", reason: "story retires the account" });
  await expect(WyrdClient.connect({ credential: key }).accessToken()).rejects.toMatchObject(KEY_REFUSED);
});

test("a rooted service acts within its callers authority", async ({ server, state }) => {
  const account = await runtimeAccount({ kind: "Service", name: "observed-service" });
  const actor = WyrdClient.connect({ credential: account.key }).forWorkload(state.rootRef.uid ?? "");
  const delegated = await actor.onBehalfOf(server.token, { audience: "wyrd" });

  expect((await (await Cards.connect({ client: delegated })).get(state.rootRef)).metadata.name).toBe(
    "observed-service",
  );
  await expect((await Principals.connect({ client: delegated })).list()).rejects.toMatchObject(DENIED);
});

test("a family bound viewer reads only that family", async ({ bundle: _ }) => {
  const admin = await Cards.connect();
  const payments = declared(await admin.declareFromPath(fixture("cards/repository_declaration/code-review.yaml")));
  const other = declared(await admin.declareFromPath(fixture("cards/repository_declaration/unrelated.yaml")));
  const created = await (await Principals.connect()).createServicePrincipal({
    name: "payments-reader",
    assignments: [{ role: "viewer", scope: { card: { family: { kind: "Verifier", name: "code-review" } } } }],
  });
  const own = await Cards.connect({ client: WyrdClient.connect({ credential: created.credential }) });

  expect((await own.list({ kind: "Verifier" })).items.map((card) => card.name)).toEqual(["code-review"]);
  expect(await own.get(payments)).toMatchObject({ metadata: { name: "code-review" } });
  await expect(own.get(other)).rejects.toMatchObject({ code: "WYRD_REGISTRY_404_CARD_NOT_FOUND" });
});

test("the card inventory counts only readable versions", async ({ server }) => {
  const admin = await Cards.connect();
  const one = declared(await admin.declareFromPath(fixture("cards/repository_declaration/code-review.yaml")));
  const other = declared(await admin.declareFromPath(fixture("cards/repository_declaration/unrelated.yaml")));
  const two = declared(await admin.declareFromPath(fixture("cards/repository_declaration/code-review-2.yaml")));
  const principals = await Principals.connect();
  const reader = async (name: string, card: PermissionScope): Promise<Cards> => {
    const created = await principals.createServicePrincipal({ name, assignments: [{ role: "viewer", scope: card }] });
    return Cards.connect({ client: WyrdClient.connect({ credential: created.credential }) });
  };
  const uids = (cards: readonly { readonly card_uid: string }[]): string[] => cards.map((card) => card.card_uid);

  const family = await (
    await reader("inventory-family", { card: { family: { kind: "Verifier", name: "code-review" } } })
  ).inventory();
  expect(family.counts).toEqual([{ kind: "Verifier", count: 2 }]);
  expect(uids(family.recent)).toEqual([two.uid, one.uid]);
  const version = await (
    await reader("inventory-version", { card: { version: { kind: "Verifier", name: "code-review", uid: one.uid } } })
  ).inventory();
  expect(version.counts).toEqual([{ kind: "Verifier", count: 1 }]);
  expect(uids(version.recent)).toEqual([one.uid]);
  const all = await admin.inventory();
  const listed = await admin.list({ kind: "Verifier", include_prerelease: true, limit: 200 });
  expect(all.counts.find((count) => count.kind === "Verifier")?.count).toBe(listed.items.length);
  const ours = [two.uid, other.uid, one.uid];
  expect(uids(all.recent).filter((uid) => ours.includes(uid))).toEqual(ours);

  const none = await Cards.connect({
    client: WyrdClient.connect({ credential: server.scopedApiKey("inventory_no_cards", ["executions:read"]) }),
  });
  await expect(none.inventory()).rejects.toMatchObject(DENIED);
  const outsider = await (
    await Cards.connect({
      client: WyrdClient.connect({
        credential: server.bootstrapServiceInTenant(server.seedTenant("inventory-other"), ["admin"], "inventory-admin"),
      }),
    })
  ).inventory();
  expect(outsider.counts.some((count) => count.kind === "Verifier")).toBe(false);
  expect(uids(outsider.recent).filter((uid) => ours.includes(uid))).toEqual([]);
});

test("the card lookup returns only live readable cards", async ({ server }) => {
  const admin = await Cards.connect();
  const one = declared(await admin.declareFromPath(fixture("cards/repository_declaration/code-review.yaml")));
  const two = declared(await admin.declareFromPath(fixture("cards/repository_declaration/code-review-2.yaml")));
  const other = declared(await admin.declareFromPath(fixture("cards/repository_declaration/unrelated.yaml")));
  const missing = { kind: "Verifier", name: "code-review", version: "9.9.9" } as const;
  const names = (response: CardLookupResponse | RelatedCardsResponse): string[] =>
    response.items.map((item) => `${item.card.name}@${item.card.version}`);
  const principals = await Principals.connect();
  const created = await principals.createServicePrincipal({
    name: "lookup-family",
    assignments: [{ role: "viewer", scope: { card: { family: { kind: "Verifier", name: "code-review" } } } }],
  });
  const family = await Cards.connect({ client: WyrdClient.connect({ credential: created.credential }) });

  const found = await family.lookup({ refs: [two, other, one, missing], include_inbound: true });
  expect(names(found)).toEqual(["code-review@1.0.0", "code-review@2.0.0"]);
  expect(found.items.map((item) => [item.spec, item.inbound_refs])).toEqual([
    [undefined, []],
    [undefined, []],
  ]);

  const byUid = { uids: [other.uid], include_spec: true };
  const own = await admin.lookup(byUid);
  expect(names(own)).toEqual(["unrelated-check@1.0.0"]);
  expect(own.items[0]?.spec).toMatchObject({ description: "Lives beside wyrd.toml but no Repository selects it." });
  await admin.delete(other);
  expect((await admin.lookup(byUid)).items).toEqual([]);
  expect(names(await admin.lookup({ refs: [two, other, one] }))).toEqual(["code-review@1.0.0", "code-review@2.0.0"]);

  // A Prompt reader never learns the Agent that references it; an exact Prompt reader who may read Agents does.
  const prompt = declared(await admin.declareFromPath(fixture("cards/ui_cards/support-reply-1.1.0.yaml")));
  const agent = declared(await admin.declareFromPath(fixture("cards/ui_cards/reply-agent.yaml")));
  const readerOf = async (name: string, scopes: PermissionScope[]) => {
    const reader = await principals.createServicePrincipal({
      name,
      assignments: scopes.map((scope) => ({ role: "viewer", scope })),
    });
    return Cards.connect({ client: WyrdClient.connect({ credential: reader.credential }) });
  };
  const users = {
    card_ref: prompt,
    direction: "inbound",
    kinds: [],
    include_spec: false,
    include_inbound: false,
    cursor: null,
  } as const;
  const uses = { ...users, card_ref: agent, direction: "outbound", kinds: ["Prompt"], include_spec: true } as const;
  const promptReader = await readerOf("lookup-prompt-family", [
    { card: { family: { kind: "Prompt", name: "support-reply" } } },
  ]);
  const seen = await promptReader.lookup({ refs: [prompt], uids: [agent.uid], include_inbound: true });
  expect(seen.items.map((item) => [item.card.name, item.inbound_refs, item.more_inbound])).toEqual([
    ["support-reply", [], undefined],
  ]);
  expect((await promptReader.related(users)).items).toEqual([]);
  expect((await promptReader.related(uses)).items).toEqual([]);
  const exact = await readerOf("lookup-prompt-version", [
    { card: { version: { kind: "Prompt", name: "support-reply", uid: prompt.uid } } },
    { card: { family: { kind: "Agent", name: "reply-agent" } } },
  ]);
  const referred = await exact.lookup({ refs: [prompt], include_inbound: true });
  expect(referred.items[0]?.inbound_refs?.map((source) => source.uid)).toEqual([agent.uid]);
  const page = await exact.related(users);
  expect([names(page), page.next_cursor]).toEqual([["reply-agent@1.0.0"], null]);
  // A Card read names only what the Card references: the Prompt's read never lists the Agent paged above.
  expect((await exact.get(prompt)).relationships).toEqual({});
  expect((await exact.get(agent)).relationships?.outbound_refs?.map((edge) => edge.ref.name)).toEqual([
    "support-reply",
  ]);
  const prompts = await admin.related(uses);
  expect(names(prompts)).toEqual(["support-reply@1.1.0"]);
  expect(prompts.items[0]?.spec).toBeTruthy();

  const none = await Cards.connect({
    client: WyrdClient.connect({ credential: server.scopedApiKey("lookup_no_cards", ["executions:read"]) }),
  });
  await expect(none.lookup({ refs: [one] })).rejects.toMatchObject(DENIED);
  await expect(none.related(users)).rejects.toMatchObject(DENIED);
  await expect(admin.lookup({ refs: Array.from({ length: 1001 }, () => one) })).rejects.toMatchObject({
    code: "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE",
  });
});
