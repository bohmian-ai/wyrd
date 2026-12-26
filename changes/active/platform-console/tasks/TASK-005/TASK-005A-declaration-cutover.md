---
id: TASK-005A
kind: implementation
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [REG-1, WF-1, WF-2, ADM-1, STORE-1, STORE-2, AC-3, AC-4, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-004]
---

# Promote supported declarations without changing active work on refusal

Use 002’s explicit authorization, 003B’s generated contracts and 004’s retained
reads. A caller can promote a supported installation, register a version and
reopen its exact bindings. [STORE-1/2](../../spec.md#persistence-and-read-limits)
requires one buildable cutover even above the sizing guideline. Splitting
persisted encodings from their readers would require an incompatible interim
state or a second decoder. Keep existing scheduling and dispatch working on
the new shape. Leave occurrence behavior to 005B, management and test sends
to 005C, recovery and history to 005D and new screens to 006–007.

## Acceptance

1. **Promote safely (STORE-2, REG-1, ADM-1, AC-3, AC-5).** Start with a populated
   installation running an active scheduled binding. Exercise the actual
   [release compatibility boundary](../../../../../architecture/operations/deployment-and-release.md#L299)
   with a retired kind, unsupported activation, dangling destination and
   retired grant independently. Refuse takeover before mutation. Compare the
   selected version, bindings, jobs and grants before and after. A rejected
   registration alone cannot prove this. Use the shipped binary against
   isolated PostgreSQL as in `server_platform/platform_admin_e2e.rs`. Trace
   `wyrd-server/src/main.rs::migrate` and serving boot through
   `wyrd-server-foundation/src/postgres.rs::ServerPostgres::connect_from_dsns`
   before scheduler startup. Schema validation alone does not establish
   compatibility of active records. Promote clean and compatible installs
   with explicit grants. Preserve those grants without deriving execution
   access from Card access. After definition removal, read seeded historical
   results and audit under their respective rights. Denied callers see neither.
2. **Register and reopen one version (REG-1, WF-1, STORE-1/2, AC-3/4).**
   Through `server_registry/pg_card_declaration_route::console_schedule_belongs_to_binding`,
   declare two Verifiers on one Agent using different inline schedules. Reopen
   by UID and read each binding through `VerificationControl::get_binding`.
   Compare Verifier, cron, zone and digest to the declaration. Change one
   schedule in a new version. Its digest must change while the sibling’s
   declaration and the prior version stay intact. Reject retired references,
   wrong targets, incompatible Verifiers and dangling references before writes.
   Use this path and promotion refusal for the early independent check
   before extending the shared shape to the remaining callers. Keep one
   verdict on the complete, buildable cutover.
3. **Publish the same model everywhere (REG-1, WF-1/2, ADM-1, STORE-1,
   AC-3/4/5).** Round-trip the [ten kinds](../../../../../architecture/wyrd-design.md#kind-catalog)
   through `console_supported_declarations` and reopen each UID, kind, name
   and version. Use `console_retired_declarations` separately. Keep Policy and
   Source nested and External nonregistrable. Check the served OpenAPI document,
   CLI, MCP discovery, Rust, Python and TypeScript clients, schemas, examples,
   docs and existing SPA authoring against the same inventory. Retired variants
   cannot be authored. Check `server_platform/pg_principal_roles` cases
   `console_permission_catalog` and `console_delivery_permissions` together.
   Accept the six explicit destination and connection operations, reject
   `triggers:write` and `operators:*`, require scoped `cards:write` for inline
   activation and preserve independent permission audit.
4. **Consume the new encoding (WF-2, STORE-1, DATA-1, AC-4).** Through real
   registration and dispatch, resolve a referenced destination with its default
   or binding override. Observe the frozen non-secret target, template and
   provenance per dispatch at creation in existing coordination. Preserve HTTP
   actions and provider fan-out. Keep evidence in Bifrost. Use the existing
   connection and provider fixtures. Seed configuration through the STORE-1
   persistence owner before registration. 005C adds the HTTP management path.

## Owners and focused proof

Follow the [binding decision](../../design/notes.md#binding-configuration--design-decision)
through `crates/wyrd-spec/src/{envelope.rs,card/verifier/mod.rs,card/trigger.rs,graph/composition.rs,refs/}`,
`crates/shared/{wyrd-loader,wyrd-client/src/cards/handle.rs}` and
`crates/wyrd/wyrd-server-registry/src/cards/{routes,resolve,service}.rs`
(`EffectiveSpecs::resolve` and `freeze`). Replace standalone references with
optional inline `runs_on: TriggerSpec`. Update the catalog and
`wyrd-spec/src/auth/access.rs::compile_binding` alongside the stored grant
encodings. Trace destination references, connection scopes and snapshots
through `wyrd-sql/src/queries/{cards,operator_connections.rs,verifier_executions.rs,operator_dispatches.rs}`
from registration through dispatch creation and claim. Use only STORE-1’s
registry and delivery scope. No conversion or evidence rewrite.

Use [C3/C4](../../acceptance.md#command-key) for inventory and activation, the
named real-server cases above and `server_transport`’s
`pg_openapi_contract::the_served_document_describes_the_composed_surface`.
Regenerate both TypeScript audiences through the existing generator and
`spa/generated/contracts.ts`. Run codegen and affected surface journeys,
examples and boundary checks. Apply [read and interaction proof](../../acceptance.md#proof-applied-to-each-task-entry)
(READ-1–3, PERF-1/2, AC-P/I) to changed operations only. Hand the exact
registered versions and bindings to 005B.
