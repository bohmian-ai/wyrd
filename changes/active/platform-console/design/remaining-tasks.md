# One console, independently deliverable tasks

Status: finalized

Keep [one acceptance decision](notes.md#remaining-delivery). A developer
can start from a clean install, declare a version, run it, inspect the
evidence and return to the same investigation. A team can operate that
workflow under explicit grants. An operator can manage capacity and recover
the installation without acquiring workspace access.

Use [005–011](delivery-sequence.md#execution-target-after-approval) for
coverage and prior evidence. The maintainer approved 21 tasks for the remaining
work. Their dependencies determine readiness. Each task has one writer
and an independent reviewer. Planning owns task files and PR boundaries.

## Where a separate PR earns its cost

Apply the [task contract](../../../spec-driven-development.md#task-contract)
to the complete journey. Keep related examples and failure cases as
checkpoints with the same writer. Split when a landed result unblocks a
consumer or an independent failure warrants a different review.

| Keep together | Why one handoff suffices |
|---|---|
| Binding registration and occurrence checks | The existing scheduler consumes the new encoding. A broken restart must block the cutover itself. |
| Card detail, kind-specific declarations and Service charts | Start with one exact Agent, then reuse its version selection, navigation and browser fixtures across kinds. Service reuses 004's chart owner. |
| Repository connection and review | Follow one installation and commit through extraction to findings. A separate setup PR repeats the GitHub fixture and delays the first complete review. |
| Role assignment and membership | The first real assignment and atomic Service account creation use the same compiler and denial cases. |
| Platform access and provisioning | The same authenticated operator creates a workspace and proves who can activate it. |
| Gateway usage, pricing and budgets | A controlled call checks the configured price, enforcement and displayed cost together. |
| Storage and ingress accounting | The [report owner](../../../../crates/wyrd/wyrd-server-analytics/src/usage/service.rs#L146) combines two aggregates. Exercise each independently, then prove when the report must withhold a total. |
| Plan changes and cycle accounting | An upgrade is only correct if the entitlement and prorated amount agree at the same instant. |
| All three guides | Use one clean installation matrix and published examples. Waiting for Bindings costs some early work but removes a second onboarding handoff. |

## What can start

Confirm 004's independent verdict and the integrated 001–004 result on
`main`, including 003B. **Base** means that result with the revised
packet approved. The tables list direct inputs. All rows must land.

Start **Bindings** and **Usage** first where writes permit. **Platform**
unlocks operator quotas. **Security** and **Gateway** are also eligible
from Base. These are five scheduling choices. They can share a time window
only when owners, writes, contracts and test resources are disjoint.

The longest dependency chain contains five tasks.
For example, **Usage → Quotas → Confirmation → Plans → Recovery**.
Prioritize Registry after Bindings. Keeping all Card views together delays
the GitHub start but avoids repeated changes to version selection and the
same browser suite. No elapsed-time saving has been measured.

## Task outcomes

### Declare a version and investigate it

| Task | Needs | Deliver and prove |
|---|---|---|
| **Bindings** | Base | Promote a compatible install, register two inline schedules and reopen the exact version. Change one binding in a new version and compare its digest, sibling and prior version. Cut over the ten kinds, grants, schemas, callers and immutable dispatch fields together. Reject incompatible takeover before jobs or grants change. Preserve historical reads. Run the registered bindings across ticks and restart. Match each execution to version, binding and due time. Prove omission stays manual and acknowledged group activity extends the quiet period before one handoff. |
| **Registry** | Bindings | Open an Agent from Registry, select its exact Verifier and return through Back. Deliver the shared version view, binding selection, Repository identity and linked file authorization. Switching versions clears stale selection. Complete kind-specific inspection across the inventory, including source, variables, relationships, capabilities and files. Compare to seeded declarations and deny linked content at its own boundary. Open pinned and fallback Service dashboards through 004's chart owner. Deduplicate visible reads, respect the four-read concurrency limit and isolate a failed panel without hydrating the Card twice. |
| **Runs** | Registry | From an Experiment compare selected Runs, measurements, curves, plots, parameters and hardware. Page missing curves only. Resolve current outputs and lineage, reject a replaced file UID and preserve selection after returning. Restore all four Experiment browser cases. |
| **Guides** | Bindings | Open or skip the guides from entry and Home. Run published Bifrost and telemetry examples in clean Rust, Python and TypeScript environments. Repeat schema registration, read a fresh row and find a newly emitted span. Preserve the protected return path. Run YAML and native fail/edit/pass examples in all three languages. Inspect both retained results by exact version, restore a shared investigation and verify sign-out isolation. Check all twelve [published paths](new_style/quickstarts/review.md). |

**Why this cut.** Splitting the persisted encodings from their readers would
require a second decoder or leave active work unsafe. Check promotion and
one declaration first inside Bindings. Keep the existing scheduler and
dispatch working at merge. The [registration case](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_card_declaration_route.rs#L8953)
checks stored schedules. The [binding response](../../../../crates/wyrd-spec/src/verification.rs#L218)
has next run but lacks the [required cadence](../../../../architecture/wyrd-design.md#L2482).
Close that gap in Bindings. A later browser view cannot fix a missing
public read. Keep digest proof with registration.

### Deliver a result and review a pull request

| Task | Needs | Deliver and prove |
|---|---|---|
| **Destinations** | Bindings | From setup through HTTP to provider fixtures, send to an unchanged saved target with only its invoke grant. Edit the channel or connection without saving. With exactly the [three draft grants](notes.md#remaining-delivery), verify the provider receives the edited target and the saved record stays unchanged. Remove each grant in turn and observe zero provider contact. Check rate limits, in-use deletion, synthetic Slack confirmation, PagerDuty warning and acceptance. Timeout stays unknown. No binding, execution or resend. |
| **Delivery history** | Destinations, Registry | Edit one binding and follow a scheduled partial failure through another replica. After target edit and credential rotation retry only the failed sibling with the frozen target and current credential. A new dispatch uses the edit. Verify revocation, authorized history, batched latest outcomes, redaction and separate test records in the browser. |
| **Reviews** | Registry | Install through the GitHub mock, select and register a Repository, check readiness and extract a real change. Distinguish selected and active versions. Preview authorized executions across versions with one filtered search. Review the same head twice with multiple Verifiers. Page and pin the right generation, inspect context, steps, highlighted source, findings and feedback, then return from the exact execution. Distinguish completion from judgment. Check incomplete reports and denied history in raw responses. |

Keep destination setup separate. A synthetic send needs no execution.
The retry journey requires a real binding, another replica and a changed
target. A passing setup test cannot establish which target a retry uses.

### Operate a workspace and the deployment

| Task | Needs | Deliver and prove |
|---|---|---|
| **Access** | Bindings | Define a role and assign it at a compatible scope. Reject empty contributions, invalidate changed grants and compare Card-only, execution-only, combined and denied reads across lists, downloads and SQL. Include destination and connection scopes. Invite, enroll, select and suspend a member. Create a Service account with no grant or one explicit role. Show the key once and leave no principal or key on invalid assignment. Retain CLI approval and credential ceilings. |
| **Security** | Base | Deliver company sign-in, workspace credential replacement and retention controls. Require fresh proof for enforcement, revoke affected sessions, prevent outage bypass and secret echo, and preserve unrelated page state. |
| **Platform** | Base | Enter the separate platform console, confirm a sensitive change as the same admin and manage administrator identities and provider configuration. Reject late callbacks, cross-plane sessions and browser recovery. Preserve authorized headless maintenance. Reserve a workspace, deliver or replace the first-owner invitation and activate once on acceptance. Race claims and test expiry, failed mail, manual handoff, suspension and protected resources. |
| **Diagnostics** | Platform | Open fleet metrics and server-only traces. Prove replica refresh changes charts alone, hidden tabs stop, unconfigured sources stop dependent work and raw responses exclude workspace sentinels. |
| **Gateway** | Base | Inspect deployments and independent usage panels with exact costs, real cursors, fallback and partial failure. Supply the bounded count and cost summary without loading full panels. Edit pricing and controls for existing User, Service account, role and workspace subjects. Exercise real calls, historical prices, unpriced attempts, duplicate UTC periods and enforcement. A budget grants no invocation rights. |
| **Capture** | Gateway | Change capture prospectively and inspect returned and retained fields. Saturate ordinary and reserved staging separately. Attribute loss while preserving dispatch, refusal, admission and settlement. |
| **Overview** | Access, Security, Reviews, Gateway, Usage | Connect integrations and Settings to eight measured first pages plus the Gateway and Usage summaries. Compare each link and amount with its source. Refuse each summary independently. Enforce ten product reads in one wave, two analytical statements in parallel and each inherited metadata ceiling. |

The [existing Settings rail](../../../../crates/wyrd/wyrd-server/wyrd-ui/spa/components/WorkspaceShell.tsx#L148)
already opens Account. Each new Settings consumer owns its working
navigation link and guarded route. Overview changes the default destination
when its sources are live. Preserve Account deep links throughout.

Keep capture separate because queue saturation can affect live dispatch
and spend. Diagnostics has its own cross-tenant disclosure risk. Overview
is the first consumer that can measure all ten reads together. It owns
composition and partial failure, while each source owns its individual budget.

### Measure usage and recover service

| Task | Needs | Deliver and prove |
|---|---|---|
| **Usage** | Base | Correct confirmed object lifetimes through the recorded store, Bifrost hourly revisions and the existing report. Distinguish current capacity from historical usage. Sixty GiB for one minute yields one GiB-hour. Gaps withhold totals. Count accepted ingress once at its original time. Exercise independent identical submissions, replay, restart and two tenants during outage. Reconcile reports across supported clients, browser and export. Local chart and CSV actions issue zero reads. Supply the overview summary. |
| **Quotas** | Usage, Platform | Raise an operator limit through Resources, reject a stale revision and keep counters and tighter workspace rules effective on a real submission. |
| **Cleanup** | Usage | Delete an eligible File over quota. Refuse stale, bound and foreign items before deletion. Show pending refresh until capacity changes and preserve historical charges. |
| **Confirmation** | Quotas | Complete one simulated plan change through the admin path. Deliver durable operations, loopback simulator, ordinary test discovery, Chromium CI selection and default development startup together. Race administrators, interrupt confirmation, restart and replay to exactly one entitlement change. |
| **Plans** | Confirmation, Cleanup | Compare and change plans through Usage and operator views. Recheck quote, authority, policy and overrides. Exercise browser return and tenant switch. Stock and priced-only OSS expose no commerce or commercial traffic. Reconcile anniversary boundaries, prorated upgrades, renewal, cancellation, tax and late corrections against [independent amounts](new_style/usage/pricing-cases.csv). Preserve accrued charges and issue a correction once. |
| **Recovery** | Plans | Drive the delinquency deadlines and restore access. Prove outages preserve entitlements and nonpayment alone never erases data. |
| **Deletion** | Plans, Platform | Request voluntary deletion with fresh proof. Fence writes, export, undo without resubscribing, and recheck payment, cancellation and holds before verified removal. Track backup expiry separately. |

Resolve the [recorded WAL restart and independent tenant failures](../acceptance.md#r--corrections-after-review-01)
in Usage. Keep Quotas and Cleanup independent. The operator changes
admission policy while the tenant deletes eligible files. Coupling them
would [delay confirmation on cleanup](new_style/usage/delivery-plan.md#7-delivery-order-and-exit-criteria).
Keep the first restart-safe provider operation ahead of broader plan work.
Delinquency and voluntary deletion have distinct triggers, clocks and
recovery rights. Neither authorizes the other. Verify their interaction
on the integrated candidate.

## Transfer the open browser cases

The [ledger](../acceptance.md#browser-assertion-transfer) keeps the exact
assertions. The table assigns the 27 rows open at design approval by
original suite and case line. Keep previously accepted cases and rerun the required
matrix on the combined candidate.

| Original suite | First capable owner |
|---|---|
| Board | Access 609. Gateway 635 and 2462. Registry 663 (Verifier) and 1770 (Home). Reviews 663 (generation) and 1277. Registry 3189. |
| Board 2582 | Gateway owns principal paging, Security owns expiration and Access owns account creation. Exercise each as it lands and run the combined case when all three exist. |
| Experiment and production host | Runs 441, 587, 671 and 912. Registry 114 covers the Model file path and denied preview. |
| Onboarding and production auth | Platform 185. Access 445. Security 460, 613, 813 and 972. |
| Usage and platform performance | Usage 75, 124 and 139. Diagnostics 197 and 251. |
| Spike | Reviews 610 and 788, including distinct latest and pinned continuations. |

## Delivery and acceptance

- Each task includes its affected contract, real consumer, failure cases,
  documentation and cleanup. Keep [STORE-1/2 and read limits](../spec.md#persistence-and-read-limits),
  [AC-P/I and AC-1–6](../spec.md#evidence), all [78 studies](delivery-sequence.md#study-coverage)
  and the [browser transfers](../acceptance.md#browser-assertion-transfer).
  Move each open assertion to the first task that can drive it. Direct
  server evidence alone cannot close a browser transfer.
- Follow [delivery](../../../spec-driven-development.md#delivery-sequence).
  Use isolated worktrees, disjoint contracts, fixtures and checks. Serialize
  competing edits to the SPA router, generated contracts and their source
  registrations, shared browser suites, migration order and packet records.
  Coordinate Gateway invocation changes and shared Cargo targets. Reassess
  after each merge. A scheduling conflict adds no permanent product dependency.
- Require independent local review, authorized PR and confirmed integration
  before a dependent start. Reuse valid evidence. No group reviews, separate
  infrastructure backlog or placeholder routes. Keep fixes with the owner.
- **One integrated deliverable.** On the same merged candidate run the
  [developer, team, resource and release journeys](delivery-sequence.md#evidence-that-crosses-workstreams).
  Reconcile all transfers and rerun required browser assertions. Verify
  OSS, priced-only and simulated hosted modes, both mocks, clean and
  incompatible installs, retired distribution removal, native bundles,
  direct and gateway entry, TLS, gRPC, old tabs and shutdown. Use the same
  immutable image IDs for startup and identity on Debian amd64/arm64 and
  Rocky amd64. Preserve [011's full matrix](../tasks/TASK-011-onboarding-release.md).
  This is final change review after all tasks land. Release remains separate.
