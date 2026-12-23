# Integration journeys to consolidate

**Start with eight groups that can reduce 45 starts to nine.** Each repeats an immutable result, an identical seed or a compatible operation on the same server. A later group should earn its place by preserving the exact trigger, state and assertions. No baseline run is needed.

## First eight groups

| Journey | Starts | Shared work and regression proof |
|---|---:|---|
| [Served OpenAPI contract](transport-journeys.md) | 22 → 1 | Keep `pg_openapi_contract::the_served_document_describes_the_composed_surface` as the [existing fixed entry](../../../active/platform-console/design/rust-build-cycle-plan.md#L991). Fetch the live document once. Run all 22 labeled checks on it. Keep live requests against the operations separate. |
| [Permission catalog](platform-journeys.md) | 4 → 2 | `console_permission_catalog` and `console_delivery_permissions` both call the entire same helper. Inspect the returned set once for both sets of assertions. Keep both 1/50-binding captures, bearer and cookie, cold restart and warm follow-up. The surviving two compositions use one database. |
| [Protected HTTP extensions](transport-journeys.md) | 4 → 1 | One state, two router compositions. Check the protected refusal, ID and code on one response, the raw route without an ID, then the authenticated panic conversion. |
| [MCP query](gateway-journeys.md) | 4 → 1 | Seed and publish the two rows once. Exercise invalid SQL, explain/analyze, delegated reads and scoped predicates with the original identities and transport. A reused plan must still refuse the wrong principal. |
| [Bifrost model registration](bifrost.md#concrete-pilot) | 5 → 1 | Register, write and publish the two requests once. Keep typed rows, filters, nested projections, JSON key lookups and duplicate registration refusal last. |
| [Bifrost timestamps](bifrost.md#concrete-pilot) | 2 → 1 | Write one orders dataset. Keep offsets, UTC and local projections and typed round trip. Leave invalid input cases independent. |
| [Composite Card declaration](registry-journeys.md) | 2 → 1 | Submit the three-Card graph once. Check leaf-first results, exact edges and one audit decision before replaying the permutation with the same operation key. Require the same root and three idempotent results. |
| [Rust SDK planner diagnostics](rust-sdk-journeys.md) | 2 → 1 | Use one live, unflushed table for the five invalid SQL inputs. Require the precise code and each named diagnostic fragment. |
| **Total** | **45 → 9** | **36 fewer starts in the proposed first cut.** |

## Full candidate inventory

These are server counts. The [separate test-count review](reduction.md#why-the-boot-and-test-totals-differ) maps the underlying 151 declarations to 53 survivors. Fixture reuse for independently named SDK cases contributes no declaration savings.

The first eight are included below. Counts follow one successful pass through each specified group, including helper calls, repeated parameter rows and explicit restarts. They are **not** the repository's total server starts, Docker projects, or elapsed-time estimates. The groups span several lanes. No duplicate lane reruns or outright deletions are credited here.

| Linked case-by-case audit | Current | Proposed | Fewer |
|---|---:|---:|---:|
| [Transport, OpenAPI, gRPC, router and SPA](transport-journeys.md) | 53 | 17 | 36 |
| [Registry, analytics, experiments and observations](registry-journeys.md) | 32 | 11 | 21 |
| [Platform, identity, roles and browser sessions](platform-journeys.md) | 20 | 10 | 10 |
| [Verification, uploads, hosted files and Artifacts](verification-journeys.md) | 14 | 6 | 8 |
| [MCP and compiled CLI](gateway-journeys.md) | 12 | 5 | 7 |
| [Bifrost registration, signals, timeline and timestamps](bifrost.md#concrete-pilot) | 16 | 4 | 12 |
| [Additional single-node Bifrost groups](bifrost-journeys.md#forge-and-scribe) | 13 | 5 | 8 |
| [Rust SDK planner matrix](rust-sdk-journeys.md) | 2 | 1 | 1 |
| **Journey consolidation** | **162** | **59** | **103** |
| [Python Jev fixture scopes](language-journeys.md) | 21 | 5 | 16 |
| [TypeScript assistant and policy desk fixture scopes](language-journeys.md) | 14 | 2 | 12 |
| [Rust SDK client-only declarations and authoring](harness.md#how-far-the-rust-sdk-proposal-reaches) | 14 | 1 | 13 |
| [Rust SDK Experiment tracking](harness.md#following-the-helpers) | 4 | 1 | 3 |
| **Combined candidate scope** | **215** | **68** | **147** |

These are opportunities to validate, not guaranteed savings. In particular, keep the experiment fault and observation count cases apart if probes lose sensitivity. Keep the queue refusal matrix separate if a final sentinel cannot order every attempted write. Keep a separate deployment when prior gateway calls can affect a cooldown. Retain independent memory-bound cases if earlier inserts can affect capacity.

### Separate opportunities outside 147

- [Oracle peer clusters](bifrost-journeys.md#oracle) could use two clusters instead of five, taking 21 node starts to nine. Inspect live-only fragment counters and plan before publishing any rows. The six-node lifecycle group needs exact evidence that both deadline and slow-consumer branches actually ran and that all nodes settled. Do not infer this from successful cleanup.
- The [nine conditional Rust SDK groups](rust-sdk-journeys.md#further-candidates-subject-to-sdk-naming-and-isolation-decisions) include two declaration pairs already counted through tenant isolation. Keep their separate names. Exclude the remaining seven groups, which would require further decisions about independent proofs and selection. Also exclude the [gateway CLI pair](gateway-journeys.md#conditional-gateway-pair-and-deliberate-separations) until tenant-specific credentials and inventory are reproduced.
- [The retirement review](retirements.md) removes tests rather than sharing their setup. [Installed CLI, browser and identity infrastructure](other.md) counts containers, package installs, browser processes and time windows separately. None of those is a WyrdTestServer start by definition.

## Ownership and verification

**Rust.** For [eligible Rust SDK cases](harness.md#eligibility), the group owns shutdown and each attempt owns a fresh tenant and key. Otherwise a surviving nextest case owns its deployment and explicit shutdown, including any required restarts or target matrices. Keep the original named checks as functions or labeled rows. Share immutable output by reference. Pass the fixture into helpers currently booting it per variant. Isolate subjects, principals, operation keys, traces and Runs. Allow sequential dependencies only when they describe a single lifecycle, such as declare then replay. Where independent cases can continue after an assertion mismatch, report all affected labels. Abort on invalid setup or unexpected mutations. Discard failed fixtures. No shared singleton, cross-test order dependency or automatic retry.

**Python and TypeScript.** Retain each collected outcome in its original story. Reuse one server for compatible cases through the existing test framework. Introduce one compatible group at a time. Keep active fixture counts bounded and restore the process environment on failure. A file split that would change a required mirrored story is outside the proposal. Never use a history reset to manufacture a fresh assertion. Preserve whole-window capture including forbidden requests.

**Acceptance.** Map each old selection to its survivor, including explicit names in active work, module filters, feature sets and standalone commands. Historical evidence remains historical. Run the real surviving triggers, verify labeled failures, exercise order-independent cases individually and in reverse, and check teardown after failure. Preserve full statement counts, read budgets, negative controls and exact side effects. Compare observed starts to the proposed counts during post-change verification. A longer serial case can still slow a parallel lane. Keep the useful groups and split back any whose timing or isolation makes the result worse. The warm local gate and end-to-end CI must each finish under one hour.
