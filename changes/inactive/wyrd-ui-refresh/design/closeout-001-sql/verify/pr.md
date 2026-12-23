# PR detail

Status: page read contract agreed; implementation and verification pending.

Approved page contract: flat PR metadata and separate verification state;
P1 review history, P2 selected generation/header and members, P3 batched
execution summaries, and P4 recorded failed requirements. Each was agreed
individually by the maintainer. Implementation and runtime proof remain pending.

### Current problems and agreed replacement

Current REVIEW_SETS_OF reads PR JSON from execution_inputs, caps member rows
at 201, groups generations in JavaScript and guesses member input timestamps
within milliseconds. Cause labels are inferred from adjacent history rather
than reading admission_cause. Labels need another registry lookup. The newer
branch's packed reviewRead is also rejected.

Use the approved flat PR records instead. Full field/nullability/layout proposal:
[closeout-001-schema.md](../../closeout-001-schema.md). Its schema/writer belong
to CLOSE-001, whose [execution state](../../../closeout-001-state.md) records
delivery and remediation separately from this worktree's baseline. Consume its
reviewed delivered source; do not assume predecessor PASS or query an old
nested schema. The following are agreed page queries, not runtime proof.

CLOSE-002 owns the entire consumer reconciliation: `loadReviewSets`, its
ReviewSets input/result types and schemas, `ReviewSets.svelte`, Repository/PR
URL helpers and routes, and execution-page PR breadcrumbs. The predecessor
state explicitly records removed-field reads and the resulting
`VerificationExecution.svelte` `generation` type error. Replace the old
consumer contract with P1–P4 rather than adding compatibility fields or fixing
only that access. Keep exact provider/generation links and independent states.

### P1: agreed review-history query

Approved by the maintainer ("Agree"): the history lists review generations
newest first, using the exact query below, standard keyset pagination (51 read,
50 displayed), newest selected initially and stable selection while paging.
An older generation pin opens that exact generation. This read contains PR
metadata only; execution statuses are read separately.

Bind provider host, stable repository ID and PR number. The Repository name in
the current route is display/navigation context; resolve provider identity through
the existing Repository owner once, or carry it in provider-based navigation.
Do not join by mutable repository owner/name or rely on a privileged SYSTEM read.

```sql
SELECT generation, observed_at, head_sha, title, full_name,
       admission_cause
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
GROUP BY generation, observed_at, head_sha, title, full_name, admission_cause
ORDER BY observed_at DESC, generation DESC
LIMIT 51;
```

One group per generation is necessary because the flat table has a row per
execution. This is not GROUPING SETS or nested member assembly. Read 51, show
50 generations. Continue by adding:

```sql
AND (observed_at < $4::timestamptz
     OR (observed_at = $4::timestamptz AND generation < $5))
```

Default selected generation is the first row of the first history page.
Following history pages does not silently select a different review. Use the
stored cause/title/name. The latest recorded timestamp determines latest,
with generation only a deterministic tie. History covers retained records for
this exact PR, not the unrelated Observe/Verify toolbar's time range. Do not
invent an epoch or hour-padding correctness bound. A trusted recorded timestamp
in a link can additionally prune its known day, without hiding old pinned IDs.

### P2: agreed selected-review member query

Approved by the maintainer ("Agree"): query the selected generation, show
50/read 51, use standard keyset pagination over Verifier name/version/UID and
execution ID, retain the generation in links and honor unavailable pins without
substituting latest. Recorded verifier_ref supplies labels and exact versions;
no registry lookup per row or member-position column. Status/verdict reads are
separate.

$4 is the selected/pinned generation. The first page does not depend on all
history pages being loaded; an exact old generation can be opened directly.

```sql
SELECT generation, observed_at, head_sha, title, full_name, admission_cause,
       verifier_card_uid, verifier_ref, execution_id,
       admission_disposition, refusal_code, refusal_message
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND generation = $4
ORDER BY verifier_ref['name'], verifier_ref['version'],
         verifier_card_uid, execution_id
LIMIT 51;
```

Read 51, display 50. Subsequent pages use the existing keyset construction over
that exact four-column order: compare name, then version text as a stable label
(not semantic precedence), then UID, then execution ID, all ascending. Build
the lexicographic OR/equality predicate with bound values; no SQL OFFSET.
The exact selected generation is carried in every page link. No member_position.
A missing pin remains missing; never substitute latest. An empty continuation
shows no more rows and a link to restart that generation's member list; no
hidden fallback to another generation.

Header projection approved by the maintainer ("Agree"): P2 also returns
frozen generation, observed_at, head_sha, title, full_name and admission_cause.
Use these identical per-generation fields for the selected header, including
an old pin absent from the loaded history page. No fifth query or traversal
of all history pages. With no retained rows, show the pinned generation as
unavailable. Do not use the latest generation's metadata for an older pin.

The returned verifier_ref supplies names and exact version links. Remove the
PR page's cards.lookup label hydration; Card deletion does not rename its
frozen metadata. Provider links use stored host/full_name/number.

### P3: agreed execution-summary query

Approved by the maintainer ("Agree"): one identity-scoped shared execution
summary query for the current page's at most 50 linked IDs:

```sql
SELECT execution_id, verifier_card_uid, status, verdict, result_id
FROM executions
WHERE execution_id IN ($1, $2 /* ... up to 50 bound IDs */);
```

Use checkpoint-selected accepted results, not the newest-produced result; no
overview time-range restriction. Match summaries by execution ID and Verifier
UID, preserve member display order, keep unavailable evidence honest, and keep
admission refusals distinct from execution status. Opening an execution uses
ordinary detail navigation, with the approved hover preload. No per-row API
calls or PR-specific verification-engine logic.

Run the identity-mode execution query from [the shared source](README.md#one-id-set-execution-query-for-session-members-and-pr-rows) once for these at most
50 IDs. Associate results by execution ID and Verifier UID. Do not put a
PR predicate in the verifier engine or call get_execution for each row.
A metadata refusal can be shown as a recorded admission refusal independently
of whether execution evidence is readable; do not manufacture a lifecycle
status or verdict from missing evidence.

### P4: agreed failed-requirement read

Approved by the maintainer ("Agree"): batch the selected accepted result IDs
from P3, skip the read when no results exist, display recorded failed requirement
IDs without recomputing verdicts, and retain readable status/verdict when output
permission fails. Do not fetch full step outputs or report files.

The current UI shows failed requirement IDs. Keep that behavior by reading
only the selected result IDs returned by P3, in one query:

```sql
SELECT result_id, execution_id,
       to_json(output -> 'requirements') AS requirements
FROM bifrost.verification.execution_outputs
WHERE result_id IN ($1, $2);
```

Bind 1…50 selected result IDs, skip when none exist. Project recorded requirement
judgments, not whole step outputs/reports. Selecting recorded failed IDs for
display is not recomputing the verdict. Keep this query separate from P3 so
missing sensitive-output permission does not hide otherwise-readable status
and verdict. No new failed_requirement_ids column or public API.

Clicking a report/execution uses the existing execution page/read. PR membership
is not a progress/result authority; do not compute an overall review verdict.

### PR read budget and permissions

After provider identity is resolved: initial latest page costs at most four
Bifrost statements in four dependent waves (history → members → summary →
requirements). Frozen names need no Card lookup. If selected generation is
already known, history/member reads can start together. Member continuation
reads P2/P3/P4 only, independent of member count. History continuation reads P1
only, leaving the selected execution page intact. Resolve an old name-based
route through the existing Repository owner once, not per row; count that
separately rather than treating identity resolution as free.

History and metadata rows can render before statuses; statuses/verdicts can
render before requirements. Failure of P4 affects failed-requirement display,
not status. A refused PR read never falls back to execution-input JSON.
The metadata list describes retained rows; do not invent an expected member
count, an all-history completeness guarantee or a new recovery mechanism.


## Implementation evidence required

Use existing tests for accepted-result selection, applicable filters, cursor
boundaries and permission failures. Capture row-independent statement budgets
at 1 and 50 rows; verify Bifrost range/identity pruning with existing evidence.
The newly specified SQL has not been runtime-verified: the local backend probe failed with
transport down. No production changes are authorized by this document alone.

## SvelteKit navigation

Follow the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
Use internal links and existing authenticated route loads so hovering a specific
execution, PR or page link preloads that destination. Do not fetch all linked
rows eagerly. The approved SQL and per-load budgets remain unchanged.
