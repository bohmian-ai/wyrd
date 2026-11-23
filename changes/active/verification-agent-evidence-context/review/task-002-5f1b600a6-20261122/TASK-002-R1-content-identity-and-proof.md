---
id: TASK-002-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
requirements: [REQ-010, REQ-013]
original_task: ../../tasks/TASK-002-agent-tool-sources.md
review_base: 12c424aeb439ed209a5df845d7bf772ad8410486
review_candidate: 5f1b600a656332403d2a8639998e25a6105d8c71
findings: [FIND-TASK-002-1, FIND-TASK-002-2, FIND-TASK-002-3, FIND-TASK-002-4, FIND-TASK-002-5, FIND-TASK-002-6, FIND-TASK-002-7, FIND-TASK-002-8, FIND-TASK-002-9]
---

# Preserve selected tool identity and complete evidence delivery

An Agent must receive all supported content from the selected, authorized tool,
continue with a valid call/result history, and expose exact provenance through
each shipped SDK. Correct the four verified behavior defects and public export
gap, then supply the missing language, retry/recovery and acceptance evidence.
The complete diagnoses, source locations and authority are retained once in
[findings-validation](findings-validation.md); this task references that record.

## Correction boundary

- **Content and continuation (FIND-1/3, REQ-013):** extend the existing shared
  ToolOutput/remote conversion and session history owners. Independent text must
  survive alongside structured cells and images; a continued provider request
  must retain the originating assistant call and matching result. Keep bounded
  delivery, journal capture, provider-native media, output digest/bytes and call
  identity in the existing pipeline.
- **Exact source selection (FIND-2/4, REQ-010/013):** combine compatible selections
  of the same explicit exact Mcp version at the existing selection/binding owner.
  Reuse existing collision detection for actual incompatible identities. At the
  existing external registration owner enforce the pinned UID before using a
  replacement connection or sending arguments. Keep tenant isolation, exact
  per-call grants/audit, availability checks and ordinary unbound lookup behavior.
- **Public projections (FIND-5/7, REQ-013 and mandatory item docs):** expose the
  required identity/source types through current shared-client and SDK public
  owners. Complete only the missing contract exports and three documented Rust
  items identified in validation. Keep generated definitions generator-owned.
- **Proof (FIND-6/8/9):** reuse existing language journeys, engine retry/recovery
  fixtures, registered MCP discovery, and benchmark owners. Evidence gaps do not
  authorize a production rewrite; change behavior only if focused proof exposes
  a defect.

The already approved revision 8 settles per-attempt resolution. Align the stale
Agent architecture paragraph, original task revision/scenario wording and any
affected public documentation with it, preserving prior evidence and its disclosed
TDD history. This is bounded alignment, not another permission to choose recovery
semantics. No new material design decision is required.

## Observable closure scenarios

Implement and prove one scenario at a time, recording actual test names, precise
commands and RED/GREEN before production changes. Existing proof may be reused
where the assertion and dependency boundary still apply.

1. **Replaced exact registration is refused** (FIND-4; REQ-010/013). Through the
   real registered MCP/hosted journey bind UID A, call once, then delete A and
   redeclare the same name/version at another permitted endpoint as UID B. The
   existing attempt sends no call to B, returns no B content, and records the
   refusal against A. A later binding resolves B and cannot inherit A's exact
   grant. Preserve normal same-attempt calls and the existing deletion-only case.
2. **Supported mixed content stays complete** (FIND-1; REQ-013). The registered
   server returns distinct explanatory text, structured cells and an image.
   Inspect the real hosted provider request and retained journal/continuation:
   all supported parts survive without metadata-only image substitution. Preserve
   bounded-result handling, errors and digest/count semantics.
3. **Continued session has a valid exchange** (FIND-3; REQ-013). Complete one
   session run containing a tool result with cells/image, then continue it.
   Inspect the actual outgoing continued request: originating assistant call,
   matching result and native media remain in a valid provider grouping. A fake
   provider that accepts any request cannot alone establish closure. Use the
   current session/request-builder integration owner, not a new session engine.
4. **Compatible exact selections form a union** (FIND-2; REQ-010). Select the same
   explicit exact registration twice with disjoint narrowing, then overlapping
   narrowing. Each selected tool is offered once. Preserve genuine name/identity
   collision refusal. Prove pure selection and registered hosted consumption;
   this finding does not add mixed omitted/explicit-version composition rules.
5. **SDK users author and inspect the capability** (FIND-5/6; REQ-010/013).
   Public Rust and TypeScript imports name the required source/identity types and
   consume typed external call records. Extend existing Python and TypeScript
   verifier journeys: public authoring → declaration/execution against
   WyrdTestServer plus repository Postgres → SDK details readback, checking exact
   UID/tool and Card version, with a bounded refusal case. Reuse the existing
   server mock/registration path; offline shape assertions are supplemental.
6. **Later attempts rebind** (FIND-8; REQ-010). Bind unversioned v1, end the
   attempt through retry or interruption, change the eligible registration/catalog
   to v2, then drive the same execution's later attempt and recovered execution.
   Assert offered definitions and exact recorded identity reflect new resolution.
   Within one attempt retain the original binding. Do not add cross-attempt pin
   storage or new recovery guarantees.
7. **Mandatory docs and evidence are complete** (FIND-7/9). Add the three missing
   method rustdocs with conversion/comparison semantics; no runtime test is needed
   for documentation alone. Supply a full clean VALID existing verification L1
   benchmark and official comparison to the newest matching experiment/host
   history record, plus the sanctioned added/moved wait mapping. Existing dirty
   smoke L2 records remain diagnostics. No new numerical threshold, external
   network measurement or benchmark framework is required.

## Verification owners and runners

- Selection/permission contracts: wyrd-spec inline tests, existing
  `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E '<actual focused selectors>'`.
- Hosted registration/content/identity and retry/recovery: current wyrd-mcp
  journey module and engine integration owners, repository Postgres lifecycle
  from the original task's C6; select only actual focused tests. Use the canonical
  `scripts/postgres/with-test-postgres.sh` wrapper through mise with the owning
  migration task. Register/discover against the actual controlled MCP server.
- Session/provider assertions: existing skald-agent integration and request-builder
  tests via focused nextest selectors; server-independent protocol checks at this
  boundary complement the hosted journey.
- Language proof: existing Python and TypeScript verifier integration modules,
  using the setup/build/Postgres lifecycle in `py:test:integration` and
  `ts:test:integration`; run focused module/test selectors rather than complete
  journey suites. Implementers record actual selectors after naming assertions.
- Required affected checks: Rust fmt/lints, check:deps, codegen:check; Python
  format/lints/typecheck and public-import checks; TypeScript format/lints/types,
  public package/N-API checks. Restore ordinary development bindings after
  benchmark-specific SDK builds when required by their existing task.
- Performance: `mise run bench:l1:verification`, clean and full, using existing
  official readers/comparison workflow and newest matching history reference.
  Make the history source available when obtaining that reference. Report actual
  execution and limits; no performance regression is alleged by missing proof.

Run Cargo-backed commands sequentially. Keep exact focused commands for every
new/named test and candidate-bound results in these closure entries. Broader
integrated journey suites and whole-change gate remain change-review work.

## Preserved behavior and non-goals

Keep direct internal dispatch, standard external MCP transport/credentials,
accepted-authority lifetime, exact and All grant meanings, source revocation,
workspace isolation, typed media and async/non-blocking audit/recording ownership.
Do not add per-tool Cards, another permission resource, duplicate dispatch or
recording pipeline, arbitrary content kinds, external calls from code.run, or a
media-returning built-in solely for this remediation. Do not erase TDD violations,
manufacture historical RED, or change production solely to fill an evidence gap.
