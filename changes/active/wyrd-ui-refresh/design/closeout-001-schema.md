# CLOSE-001: approved flat PR review schema

Status: approved. The maintainer reaffirmed that all PR work was already
approved on 2026-11-30. The former proposed/pending labels were stale; do not
request schema approval again. CLOSE-001 integrates and adapts the existing
PR-REVIEWS implementation to this contract; page implementation stays CLOSE-002.
No new production change or integrated verification is claimed by this record.

## Existing implementation and remaining execution work

The implementation source is the existing worktree
`../wyrd-ui-refresh-UIPERF-PR-REVIEWS`, branch
`task/wyrd-ui-refresh/UIPERF-PR-REVIEWS` at `b73be90b1`. At the 2026-11-30
inspection it was not integrated into the core UI-refresh branch, and its table
still stored `frozen_members` as a nested array. CLOSE-001 reuses that table,
GitHub writer, admission facts and selected Oracle fixes; it adapts their row
shape to the approved flat contract below. It does not rebuild PR handling.

The dirty FIND-8 recovery/acknowledgment work is excluded. Keep/adapt/defer/exclude
instructions live in [the approved branch disposition](closeout-001-disposition.md).
Integration, row-builder adaptation and focused native verification remain
execution work, not open design or further approval requirements.

## Table and row meaning

Keep `bifrost.github.pull_request_reviews`, owned by the GitHub component.
One immutable row represents one Verifier execution admitted for a PR review
generation. That includes reserved executions and executions refused at admission:
the existing admission model allocates execution_id and verifier_card_uid for
both. Do not invent a separate refused-member record type or a missing-execution
placeholder. The table contains PR/admission metadata; execution lifecycle,
verdict, requirements and result payload remain in ordinary verification tables.

PR identity is `(host, repository_id, pr_number)`. A fresh review of the same
head commit is a new generation, so head_sha is not a generation identity.
Generation identity is an opaque UUID stored as the existing text type; never
extract time from it. All rows in a generation repeat the same frozen PR facts
and observed_at. These repeated scalar values replace the old member array;
no generation header table is introduced.

## Authored fields — exact order

All fields are required unless marked nullable.

| Column | Arrow / SQL meaning | Nullable | Source and purpose |
|---|---|---|---|
| host | Utf8 / TEXT | No | Canonical GitHub provider host; distinguishes providers. |
| repository_id | Utf8 / TEXT | No | Stable provider repository identity; independent of renames. |
| pr_number | Int64 / BIGINT | No | Positive PR number within that repository. |
| head_sha | Utf8 / TEXT | No | Head commit frozen for this review. |
| title | Utf8 / TEXT | No | PR title frozen at admission. |
| full_name | Utf8 / TEXT | No | Repository owner/name frozen at admission, used with host/number for the provider link. |
| admission_cause | Utf8 / TEXT | No | Existing admission-cause spelling, including fresh_review for an explicit request. |
| generation | Utf8 / TEXT | No | Existing opaque UUID identifying this review admission. |
| observed_at | Timestamp(Microsecond, UTC) / TIMESTAMP_LTZ | No | Existing admission timestamp owned by PostgreSQL, identical across the generation's rows. |
| repository_policy_ref | Existing CardRef STRUCT | No | Exact selected Repository policy and the row's existing Repository read parent. |
| request_key | Utf8 / TEXT | Yes | Existing explicit fresh-review request key, when applicable. |
| delivery_id | Utf8 / TEXT | Yes | Existing provider delivery identity, when applicable. |
| execution_id | Utf8 / TEXT | No | Existing member execution identity, including refused executions. |
| verifier_card_uid | Utf8 / TEXT | No | Existing exact Verifier UID; direct join/filter column for ordinary verification data. |
| verifier_ref | Existing CardRef STRUCT | No | Frozen exact Verifier identity/name/version, retained from the old member record. |
| admission_disposition | Utf8 / TEXT | No | Existing reserved or refused admission decision; immutable, not current execution status. |
| refusal_code | Utf8 / TEXT | Yes | Existing recorded sanitized refusal code; NULL for a reserved execution. |
| refusal_message | Utf8 / TEXT | Yes | Existing recorded sanitized refusal message; NULL for a reserved execution. |

CardRef reuses the branch's existing Arrow struct with required Utf8 children
`kind, name, version, uid`; kind is Repository or Verifier respectively. These
are ordinary scalar reference structs on a row, not member arrays. There is
no UNNEST or multi-member decoder. Retaining the canonical type avoids inventing
another reference representation. Frozen refs allow historical names/versions
to display without resolving the current registry.

`verifier_card_uid` is projected from verifier_ref.uid by the same row builder,
not supplied independently. Keeping the scalar alongside the reference earns
its place as the direct verification join key and Bloom column. Do not add a
second independently mutable source of Verifier identity.

Preserve the existing request/delivery rule: at most one of request_key and
delivery_id is populated. This contract does not introduce a stronger exactly-one
requirement. Admission and refusal fields come from the existing recorded
admission decision, not a new status engine.

### admission_cause mapping — approved

The maintainer agreed the explained existing assignment. The GitHub owner
uses the delivered webhook action through PullRequestEvent::cause / the
PullRequestCause enum; opened, reopened, ready_for_review and synchronize keep
those spellings. An edited event qualifies only for a base-branch change.
An explicit Wyrd fresh-review request assigns fresh_review. The existing enum
also preserves converted_to_draft and closed when that delivered observation
actually admits work against the current fetched PR state; it is the trigger
label, not a claim that closed/draft PRs are ordinarily reviewed. Admission
freezes the cause in its pins, and the table writer copies cause.as_str().
No new inference, diff analysis or verification-engine behavior is introduced.
This field assignment is part of the approved flat-row contract.

## Existing shared and managed columns — unchanged

Continue using the existing DomainTable schema helpers, not a second column
ledger. Append these six existing nullable Utf8 shared dimensions after the
18 authored fields:

- service_name
- service_version
- deployment_environment
- subject_kind
- subject_name
- subject_version

Then the normal managed-column owner appends, in its existing order:

| Column | Existing type | Nullable |
|---|---|---|
| workload_card_uid | Utf8 | Yes |
| subject_card_uid | Utf8 | Yes |
| run_id | Utf8 | Yes |
| sub_principal_id | Utf8 | No |
| act_principal_id | Utf8 | No |
| wyrd_request_id | Utf8 | No |
| wyrd_ingested_at | Timestamp(Microsecond, UTC) | No |

The Repository policy is the managed subject/read parent, as in the existing
branch. Preserve existing workload/actor attribution and stamped dimension
resolution. Do not reuse verifier_card_uid as the row's subject or replace the
Repository permission scope with a Verifier scope.

There is no tenant_id column. Existing Bifrost tenant isolation and grant
checks apply. Only the GitHub owner writes; public appends remain refused.

## Logical identity and physical layout

Within the existing tenant boundary, the logical row identity is:

`(host, repository_id, pr_number, generation, execution_id)`.

This is an append-only Bifrost record, not a new PostgreSQL primary key,
UNIQUE constraint, upsert, mutable execution-head record or FK mechanism.
Use the existing outbox/Bifrost write path; verification tables and queued
admission do not acquire PR-record dependencies.

Retain the branch's physical layout:

- Time column: observed_at.
- Partition: UTC day(observed_at), with no additional partition dimension.
- Sort keys: host ASC, repository_id ASC, pr_number ASC, observed_at DESC,
  generation DESC. Exactly the already-approved five keys; no cap expansion.
- Creation-default Blooms: existing attribution set
  (service_name, subject_name, workload_card_uid, subject_card_uid, run_id),
  existing PR lookup fields (host, repository_id, pr_number, head_sha,
  generation, request_key, delivery_id), plus the two newly promoted member
  lookup fields execution_id and verifier_card_uid. Fourteen total, within the
  existing limit of sixteen. Preserve existing Bloom settings and tenant
  overrides; no new tuning option.
- Retention: existing built-in/tenant policy mechanisms; no special PR recovery
  or retention promise and no deployed-data backfill.

observed_at determines the latest review; generation breaks timestamp ties.
Physical clustering groups a review's flat rows but does not promise their
return order. CLOSE-002 implements the agreed stable verifier-name display
ordering using the frozen reference and existing identity tie-breaks. There
is no member_position column or implicit binding-order contract.

## Link to ordinary verification data

Use execution_id to identify the execution and verifier_card_uid to identify
its exact Verifier. Ordinary execution_inputs/events/results/outputs remain
the source of execution identity, lifecycle, selected outcome and payload.
The PR row never copies verdict/status/result payload into a second authority.
A refused admission retains its existing execution ID and refusal facts; its
admission_disposition remains refused even though ordinary execution evidence
records its terminal execution state.

PR title/head/policy/cause and admission disposition are frozen facts; later
execution transitions do not append rewritten copies of this metadata row.
GitHub records through the existing asynchronous outbox. No verifier-pipeline
stage waits for PR metadata recording, visibility or recovery. Existing
queued-input acknowledgment and activation guarantees remain unchanged.

## Change from the branch and focused proof

Retain the existing 12 generation metadata fields. Remove frozen_members and
promote each member to a row, retaining execution_id, verifier_ref,
admission_disposition, refusal_code and refusal_message, and projecting the
scalar verifier_card_uid. Apply the same generation metadata to each row.
Do not introduce a new metadata table, row-order column or reader endpoint.
Declare the schema at PullRequestReviewsTable, adapt the existing GitHub row
builder and registration/authorization tests; generate affected contracts
through their existing generators. Oracle accepts SELECTs, not this table's
DDL; the above defines the approved schema for the existing DomainTable owner.

Acceptance for the schema/writer part of CLOSE-001:

- A generation with two Verifiers writes two rows with the same PR facts,
  generation and observed_at, and different execution/Verifier identities.
- A reserved and refused member both retain their actual execution IDs and
  exact Verifier refs; only refusal fields differ as the existing decision
  requires. Existing admission data supports required IDs for both.
- Re-reviewing the same head preserves the older generation and records a new
  one; PR rename/title edits do not rewrite old frozen facts.
- The recorded Repository scope continues to allow its custom-role readers,
  refuse unreadable/other-tenant reads and prevent public writes.
- A PR-metadata recording failure does not become a verifier admission or
  execution prerequisite. No FIND-8 recovery/ACK machinery is carried over.

Use the existing row-builder tests for field mapping and the existing GitHub
integration seam for actual writes/permissions/independence. Do not duplicate
Bifrost batch/WAL guarantees or pin SQL/schema-builder syntax. Oracle fixes
and their own evidence remain as listed in closeout-001-disposition.md.

## Evidence and execution boundary

Inspected the PR-REVIEWS branch's PullRequestReviewsTable, FrozenMember and
PullRequestExecution: both reserved/refused members have an ExecutionId,
CardUid and exact CardRef; the current table stores them in a list. Inspected
DomainTable::with_shared_dimensions, MANAGED_COLUMNS and existing physical
layout declarations. This document reconciliation changes no production source or table.

The field/nullability/identity/layout contract is approved and complete for
CLOSE-001 planning. Do not turn its implementation adaptation into another schema
approval. PR-page SQL has its own agreed owner in
[the PR page contract](closeout-001-sql/verify/pr.md); its implementation remains
CLOSE-002 rather than an expansion of this task.
